//! Process-wide state: what the UI thread, the net thread and the audio thread share, and the
//! handles Tauri's managed state owns.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::audio;
use crate::proto::{MuteCommand, MutePhase, PhoneMute};

/// Lock a `Mutex` without ever panicking on poison. None of our locked data has a "broken
/// half-updated" invariant — every guard either does a single assignment or a clone — so if some
/// other thread panicked while holding the lock, recovering the inner value is strictly better than
/// cascading that panic into every future lock holder.
pub(crate) trait LockExt<T> {
    fn lock_safe(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> LockExt<T> for Mutex<T> {
    fn lock_safe(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Settings shared by the network worker, audio callbacks and UI commands.
pub(crate) struct Shared {
    pub(crate) clip_volume: AtomicU32,
    pub(crate) denoise: AtomicBool,
    pub(crate) vad_bits: AtomicU32,
    /// Effective local state: gates the output and drives the UI.
    pub(crate) muted: AtomicBool,
    /// Only control/UI threads take this lock. Audio threads read the one-word gate above.
    pub(crate) mute: Mutex<MuteSync>,
    /// Pairing code typed by the user (empty for known devices).
    pub(crate) code: Mutex<String>,
}

/// The Android status is periodic even without audio. PONG or audio alone cannot
/// keep an open mix alive when the phone stops reporting its mute state.
const MUTE_TIMEOUT: Duration = Duration::from_millis(2500);
const RETRY_AFTER: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, Debug)]
pub struct MuteStatus {
    attempt: u32,
    revision: u32,
    pub muted: bool,
    ready: bool,
    blocked: bool,
    unmuting: bool,
    legacy: bool,
}

#[derive(Default)]
pub(crate) struct MuteSync {
    attempt: u32,
    // UI snapshot, distinct from both the phone revision and the wire operation ID.
    revision: u32,
    phone: Option<PhoneMute>,
    reported_at: Option<Instant>,
    operation: u32,
    pending: Option<MuteCommand>,
    sent_at: Option<Instant>,
}

impl MuteSync {
    fn status(&self) -> MuteStatus {
        let ready = self.reported_at.is_some()
            && self.phone.is_some_and(|p| p.phase == MutePhase::Confirmed)
            && self.pending.is_none();
        MuteStatus {
            attempt: self.attempt,
            revision: self.revision,
            muted: !ready || self.phone.is_some_and(|p| p.muted),
            ready,
            blocked: self.phone.is_some_and(|p| p.phase == MutePhase::Failed),
            unmuting: self.pending.is_some_and(|cmd| !cmd.on),
            legacy: self.phone.is_some_and(|p| p.revision.is_none()),
        }
    }

    fn enqueue(&mut self, on: bool) {
        // IDs belong to one session key, not to the CT datagram (a retry has a new CT counter).
        self.operation = self.operation.saturating_add(1);
        let expected = self.phone.and_then(|p| p.revision).unwrap_or_default();
        self.pending = Some(MuteCommand { on, id: self.operation, expected });
        self.sent_at = None;
    }

    fn suspend(&mut self, new_key: bool) {
        self.reported_at = None;
        if new_key {
            self.operation = 0;
            self.phone = None;
        }
        // Carry only a protective mute into a new connection. An uncertain
        // unmute may already have reached the phone. Supersede it with mute.
        if self.pending.is_some_and(|cmd| new_key || !cmd.on) {
            self.enqueue(true);
        }
    }

    fn report(&mut self, phone: PhoneMute, now: Instant) {
        if self.phone.is_some_and(|prior| {
            prior.revision.is_some() != phone.revision.is_some()
                || phone.revision < prior.revision
                || phone.ack < prior.ack
        }) || phone.ack > self.operation
        {
            return;
        }
        self.phone = Some(phone);
        self.reported_at = Some(now);
        if let Some(cmd) = self.pending {
            // A local phone tap can supersede an operation whose first reply got
            // lost. Its latest state and the processed ID travel together.
            let acknowledges =
                if phone.revision.is_some() { phone.ack == cmd.id } else { cmd.on && phone.muted };
            if self.sent_at.is_some() && acknowledges && phone.phase != MutePhase::Saving {
                self.pending = None;
                self.sent_at = None;
            }
        }
    }

    fn due(&mut self, now: Instant) -> Option<Vec<u8>> {
        let cmd = self.pending?;
        let phone = self.phone?;
        if self.sent_at.is_some_and(|sent| now.saturating_duration_since(sent) < RETRY_AFTER) {
            return None;
        }
        self.sent_at = Some(now);
        cmd.body(phone.revision.is_none())
    }
}

impl Shared {
    pub(crate) fn vad(&self) -> f32 {
        f32::from_bits(self.vad_bits.load(Ordering::Relaxed))
    }

    pub(crate) fn reset_mute(&self) {
        let mut sync = self.mute.lock_safe();
        self.muted.store(true, Ordering::Release);
        *sync = MuteSync::default();
    }

    pub(crate) fn mix_ready(&self) -> bool {
        self.mute.lock_safe().status().ready
    }

    fn update_mute(&self, edit: impl FnOnce(&mut MuteSync)) -> (MuteStatus, bool) {
        let mut sync = self.mute.lock_safe();
        let before = sync.status();
        let previous = sync.phone;
        edit(&mut sync);
        let changed = sync.status() != before || sync.phone != previous;
        if changed {
            sync.revision = sync.revision.wrapping_add(1);
        }
        let status = sync.status();
        self.muted.store(status.muted, Ordering::Release);
        (status, changed)
    }

    pub(crate) fn begin_mute(&self, attempt: u32) -> MuteStatus {
        self.update_mute(|sync| {
            sync.attempt = attempt;
            sync.suspend(true);
        })
        .0
    }

    pub(crate) fn suspend_mute(&self, new_key: bool) -> MuteStatus {
        self.update_mute(|sync| sync.suspend(new_key)).0
    }

    /// The IPC result also corrects the UI if a phone report raced a click.
    /// Only a new, explicit click on the *current* snapshot can open the mic.
    pub(crate) fn request_mute(&self, on: bool, attempt: u32, revision: u32) -> MuteStatus {
        self.update_mute(|sync| {
            let status = sync.status();
            if status.attempt != attempt || attempt == 0 {
                return;
            }
            if on {
                // A cancellation can arrive through IPC before the unmute
                // it cancels, or while the phone is saving its own unmute.
                // Keep a protective request even without a current report.
                if sync.pending.is_none() || status.unmuting {
                    sync.enqueue(true);
                }
            } else if status.ready
                && status.muted
                && !status.legacy
                && status.revision == revision
                && sync.operation < u32::MAX - 1
            {
                sync.enqueue(false);
            }
        })
        .0
    }

    pub(crate) fn on_mute_report(&self, report: PhoneMute, now: Instant) -> Option<MuteStatus> {
        let (status, changed) = self.update_mute(|sync| sync.report(report, now));
        changed.then_some(status)
    }

    pub(crate) fn poll_mute(&self, now: Instant) -> (Option<MuteStatus>, Option<Vec<u8>>) {
        let mut sync = self.mute.lock_safe();
        let expired = sync.reported_at.is_some_and(|t| now.saturating_duration_since(t) >= MUTE_TIMEOUT);
        if expired {
            sync.suspend(false);
            sync.revision = sync.revision.wrapping_add(1);
            self.muted.store(true, Ordering::Release);
        }
        (expired.then(|| sync.status()), sync.due(now))
    }
}

/// A background thread plus its stop flag, joined on `stop()`.
pub(crate) struct Worker {
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) handle: Option<JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub struct AppState {
    pub(crate) client_name: String,
    /// Only successful credential reads are cached. A locked key store can be retried.
    pub(crate) credentials: Mutex<Option<crate::store::Credentials>>,
    pub(crate) shared: Arc<Shared>,
    // Serializes connect / disconnect / shutdown end to end: they are async commands and could
    // otherwise interleave (a Disconnect landing inside a Connect would leave the new worker alive).
    pub(crate) lifecycle: Mutex<()>,
    pub(crate) net: Mutex<Option<Worker>>,
    pub(crate) discovery: Mutex<Option<Worker>>,
    /// Native cpal output (alive while connected).
    pub(crate) output: Mutex<Option<audio::Output>>,
    pub(crate) tracks: Mutex<crate::player::Library>,
    /// Linux virtual-mic module indices (to unload on exit).
    pub(crate) pulse_modules: Mutex<Vec<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> Shared {
        let s = Shared {
            clip_volume: AtomicU32::new(100),
            denoise: AtomicBool::new(false),
            vad_bits: AtomicU32::new(0),
            muted: AtomicBool::new(true),
            mute: Mutex::default(),
            code: Mutex::new(String::new()),
        };
        s.begin_mute(1);
        s
    }

    fn report(muted: bool, ack: u32, revision: u64) -> PhoneMute {
        PhoneMute { muted, phase: MutePhase::Confirmed, ack, revision: Some(revision) }
    }

    fn closed(s: &Shared) -> bool {
        s.muted.load(Ordering::Acquire)
    }

    #[test]
    fn first_mix_requires_a_confirmed_report_and_loss_closes_it() {
        let s = shared();
        let now = Instant::now();
        assert!(closed(&s) && !s.mix_ready());
        assert!(!s.request_mute(false, 1, 0).ready);
        let mut phone = report(true, 0, 0);
        phone.phase = MutePhase::Saving;
        assert!(!s.on_mute_report(phone, now).unwrap().ready);
        phone.phase = MutePhase::Failed;
        assert!(s.on_mute_report(phone, now).unwrap().blocked);
        assert!(closed(&s) && !s.mix_ready());
        assert!(s.on_mute_report(report(false, 0, 1), now).unwrap().ready);
        assert!(!closed(&s));
        assert!(s.poll_mute(now + MUTE_TIMEOUT - Duration::from_millis(1)).0.is_none());
        assert!(!s.poll_mute(now + MUTE_TIMEOUT).0.unwrap().ready);
        assert!(closed(&s) && !s.mix_ready());
        assert!(s.on_mute_report(report(false, 0, 1), now + MUTE_TIMEOUT).unwrap().ready);
        s.suspend_mute(false);
        assert!(closed(&s) && !s.mix_ready());
        s.reset_mute();
        assert!(!s.mix_ready());
    }

    #[test]
    fn a_matching_value_is_not_an_acknowledgement_for_a_lost_mute() {
        let s = shared();
        let now = Instant::now();
        let initial = s.on_mute_report(report(true, 0, 0), now).unwrap();
        let opening = s.request_mute(false, 1, initial.revision);
        assert!(opening.unmuting && closed(&s));
        let first = s.poll_mute(now).1.unwrap();
        assert_eq!(PhoneMute::parse(&first).unwrap().ack, 1);
        let muting = s.request_mute(true, 1, initial.revision);
        assert!(!muting.unmuting && !muting.ready);
        let second = s.poll_mute(now).1.unwrap(); // this datagram gets lost
        assert_eq!(PhoneMute::parse(&second).unwrap().ack, 2);
        // Old "muted", followed by the phone's confirmation of operation 1.
        s.on_mute_report(report(true, 0, 0), now);
        s.on_mute_report(report(false, 1, 1), now);
        assert!(closed(&s) && !s.mix_ready());
        assert!(!s.request_mute(false, 1, muting.revision).unmuting);
        assert_eq!(s.poll_mute(now + RETRY_AFTER).1.unwrap(), second);
        let ack = s.on_mute_report(report(true, 2, 2), now + RETRY_AFTER).unwrap();
        assert!(ack.ready && ack.muted);
        assert!(s.poll_mute(now + 2 * RETRY_AFTER).1.is_none());
    }

    #[test]
    fn an_intervening_phone_mute_stops_the_unmute_retry() {
        let s = shared();
        let now = Instant::now();
        let initial = s.on_mute_report(report(true, 0, 8), now).unwrap();
        s.request_mute(false, 1, initial.revision);
        let body = s.poll_mute(now).1.unwrap();
        assert_eq!(PhoneMute::parse(&body).unwrap().revision, Some(8));
        // The confirmation of revision 9 is lost. At 125 ms the phone is muted again.
        let ack = s.on_mute_report(report(true, 1, 10), now + Duration::from_millis(125)).unwrap();
        assert!(ack.ready && ack.muted);
        assert!(s.poll_mute(now + RETRY_AFTER).1.is_none());
        assert!(s.on_mute_report(report(false, 1, 9), now + RETRY_AFTER).is_none());
        assert!(closed(&s));
        assert_eq!(s.request_mute(false, 1, initial.revision), ack);
        assert_eq!(s.request_mute(false, 2, ack.revision), ack);
        // A later explicit unmute on the phone is authoritative.
        assert!(!s.on_mute_report(report(false, 1, 11), now + RETRY_AFTER).unwrap().muted);
        assert!(s.poll_mute(now + 2 * RETRY_AFTER).1.is_none());
    }

    #[test]
    fn crossing_click_and_report_keeps_the_mix_closed_until_a_durable_result() {
        let s = shared();
        let now = Instant::now();
        let initial = s.on_mute_report(report(false, 0, 0), now).unwrap();
        s.request_mute(true, 1, initial.revision);
        s.on_mute_report(report(false, 0, 0), now);
        assert!(closed(&s));
        let body = s.poll_mute(now).1.unwrap();
        assert!(PhoneMute::parse(&body).unwrap().muted);
        let mut saving = report(true, 1, 1);
        saving.phase = MutePhase::Saving;
        s.on_mute_report(saving, now);
        assert!(closed(&s) && !s.mix_ready());
        assert_eq!(s.poll_mute(now + RETRY_AFTER).1.unwrap(), body);
        let ready = s.on_mute_report(report(true, 1, 1), now + RETRY_AFTER).unwrap();
        assert!(ready.ready && ready.muted);
        assert!(s.on_mute_report(report(true, 1, 1), now + RETRY_AFTER).is_none());
    }

    #[test]
    fn rekey_or_worker_restart_never_reissues_an_unmute() {
        let s = shared();
        let now = Instant::now();
        let initial = s.on_mute_report(report(true, 0, 3), now).unwrap();
        s.request_mute(false, 1, initial.revision);
        s.poll_mute(now);
        s.suspend_mute(false);
        s.on_mute_report(report(false, 1, 4), now);
        assert!(closed(&s));
        let cmd = PhoneMute::parse(&s.poll_mute(now).1.unwrap()).unwrap();
        assert!(cmd.muted);
        assert_eq!(cmd.ack, 2); // re-adopted key keeps its operation space
        s.begin_mute(2);
        assert!(closed(&s) && !s.mix_ready());
        assert!(s.poll_mute(now).1.is_none());
        s.on_mute_report(report(false, 0, 4), now);
        let cmd = PhoneMute::parse(&s.poll_mute(now).1.unwrap()).unwrap();
        assert!(cmd.muted);
        assert_eq!(cmd.ack, 1);
        assert!(s.on_mute_report(report(true, 1, 5), now).unwrap().ready);
        s.suspend_mute(true);
        assert!(closed(&s) && !s.mix_ready());
        assert!(!s.on_mute_report(report(false, 0, 0), now).unwrap().muted);
    }

    #[test]
    fn mute_is_not_lost_while_the_phone_is_saving_its_own_unmute() {
        let s = shared();
        let now = Instant::now();
        let initial = s.on_mute_report(report(false, 0, 0), now).unwrap();
        let mut saving = report(true, 0, 2);
        saving.phase = MutePhase::Saving;
        s.on_mute_report(saving, now);
        s.request_mute(true, 1, initial.revision);
        s.on_mute_report(report(false, 0, 2), now);
        assert!(closed(&s) && !s.mix_ready());
        let cmd = PhoneMute::parse(&s.poll_mute(now).1.unwrap()).unwrap();
        assert!(cmd.muted);
        assert!(s.on_mute_report(report(true, cmd.ack, 3), now).unwrap().ready);
    }

    #[test]
    fn a_cancellation_delivered_before_unmute_invalidates_the_button() {
        let s = shared();
        let now = Instant::now();
        let initial = s.on_mute_report(report(true, 0, 0), now).unwrap();
        let cancel = s.request_mute(true, 1, initial.revision);
        assert!(cancel.muted && cancel.revision > initial.revision);
        assert_eq!(s.request_mute(false, 1, initial.revision), cancel);
        let command = PhoneMute::parse(&s.poll_mute(now).1.unwrap()).unwrap();
        assert!(command.muted);
        let ack = s.on_mute_report(report(true, command.ack, 1), now).unwrap();
        assert_eq!(s.request_mute(false, 1, initial.revision), ack);
        assert!(closed(&s));
    }

    #[test]
    fn legacy_peers_allow_local_mute_but_only_phone_unmute() {
        let s = shared();
        let now = Instant::now();
        let legacy = |on| PhoneMute::parse(&[1, on]).unwrap();
        let initial = s.on_mute_report(legacy(0), now).unwrap();
        assert!(initial.ready && initial.legacy && !closed(&s));
        s.request_mute(true, 1, initial.revision);
        assert_eq!(s.poll_mute(now).1.unwrap(), [1, 1]);
        let ack = s.on_mute_report(legacy(1), now).unwrap();
        assert_eq!(s.request_mute(false, 1, ack.revision), ack);
        assert!(closed(&s) && s.poll_mute(now + RETRY_AFTER).1.is_none());
        assert!(!s.on_mute_report(legacy(0), now).unwrap().muted);
        s.suspend_mute(true);
        s.on_mute_report(report(true, 0, 1), now);
        assert!(s.on_mute_report(legacy(0), now).is_none());
        assert!(closed(&s));
    }
}
