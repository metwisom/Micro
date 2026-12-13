//! The connection to the phone, start to finish: SAS pairing, the authenticated HELO/KEYS exchange,
//! the sealed control channel, and the audio receive path that feeds the native output.
//!
//! One thread owns all of it. Everything it needs to be correct about on its own — nonce layouts,
//! counter freshness, mute semantics, jitter recovery, key derivation — lives in `proto`, `crypto`
//! and `jitter`, where it is unit-tested; what stays here is the sequencing between them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chacha20poly1305::aead::AeadInPlace;
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use tauri::{AppHandle, Emitter};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize;

use crate::audio::Sink;
use crate::crypto::{
    auth_tag, auth_tag_ok, b64, fingerprint, helo_auth_cipher, sas, session_cipher, sha256, unb64, unb64_32,
    unb64_n,
};
use crate::events::{Session, Stats};
use crate::jitter::JitterBuffer;
use crate::link::{send_ctl, Link};
use crate::proto::{
    ctl_nonce, ctr_fresh, next_helo_ctr, should_arm_repair, wall_ms, PhoneMute, AUDIO_HDR, AUTH_APPROVED,
    AUTH_BUSY, AUTH_DENIED, AUTH_PENDING, CTL_S2C, CT_BYE, CT_LOSS, CT_MUTE, CT_PING, CT_PONG,
    DENIED_BACKOFF, FRAME, HANGOVER, HELO_RESERVE, MSG_BUSY, MSG_PAIR_APPROVED, MSG_REPAIR, NONCE_AUDIO,
    NONCE_HELO, NONCE_KEYS, PKT_AUDIO, PK_TIMEOUT, PR_RECOMMIT_EVERY, REPAIR_GRACE, REPAIR_HINT_TTL,
    SESSION_TIMEOUT,
};
use crate::rnnoise;
use crate::state::{LockExt, Shared};
use crate::store::{is_pinned, load_helo_ctr, save_helo_ctr, save_pin_id};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneTarget {
    host: String,
    port: u16,
    pub(crate) attempt: u32,
    expected_key: Option<String>,
    // Following an unverified discovery id across IPs before the first session requires a fresh SAS.
    verify_move: bool,
}

impl PhoneTarget {
    fn expected(&self) -> Result<Option<[u8; 32]>, String> {
        self.expected_key
            .as_deref()
            .map(|value| unb64_32(value).ok_or_else(|| "Invalid remembered phone identity".to_owned()))
            .transpose()
    }
}

fn matches_phone(expected: Option<&[u8; 32]>, candidate: &[u8; 32]) -> bool {
    expected.is_none_or(|key| key == candidate)
}

struct PairCommit {
    nonce: [u8; 16],
    encoded: String,
    started: Instant,
}

impl PairCommit {
    fn new(public: &[u8; 32]) -> Result<Self, String> {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
        let encoded = b64(&sha256(&[public.as_slice(), nonce.as_slice()].concat()));
        Ok(Self { nonce, encoded, started: Instant::now() })
    }

    fn expired(&self, now: Instant) -> bool {
        // Stop re-sending the same PC before Android's 60 s absolute round limit.
        now.duration_since(self.started) >= Duration::from_secs(55)
    }
}

fn reserve_helo(
    ctr: u64,
    reserved: &mut u64,
    save: impl FnOnce(u64) -> Result<(), String>,
) -> Result<(), String> {
    if ctr >= *reserved {
        let next = ctr
            .checked_add(HELO_RESERVE)
            .filter(|v| *v <= i64::MAX as u64)
            .ok_or("storage: HELO counter exhausted")?;
        save(next)?;
        *reserved = next;
    }
    Ok(())
}

// Control heartbeats may continue indefinitely while capture is stalled.
// Keep the full adaptive prefill window, then retire stale speech once.
fn audio_gap_elapsed(last: &mut Option<Instant>, now: Instant) -> bool {
    if last.is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(500)) {
        *last = None;
        return true;
    }
    false
}

/// Decode/denoise one frame into f32 [-1,1] and push it to the native cpal output sink.
/// The audio path is fully native (no webview/JSON) — the webview only renders the UI and the
/// VU meter, fed by the separate ~30 Hz `vu` event. While the desktop is muted nothing reaches the
/// output, whatever the phone sends: "Muted" here is authoritative, not a request to the phone.
#[allow(clippy::too_many_arguments)]
fn emit_pcm(
    sink: &Sink,
    denoiser: &mut rnnoise::Denoiser,
    pcm: &[i16],
    denoise: bool,
    gate: f32,
    muted: bool,
    hold: &mut i32,
    din: &mut [f32; FRAME],
    dout: &mut [f32; FRAME],
) {
    if muted {
        return;
    }
    let mut buf = [0.0f32; FRAME];
    if denoise {
        for i in 0..FRAME {
            din[i] = pcm[i] as f32;
        }
        let vad = denoiser.process(dout, din);
        let mut mute = false;
        if gate > 0.0 {
            if vad >= gate {
                *hold = HANGOVER;
            } else if *hold > 0 {
                *hold -= 1;
            } else {
                mute = true;
            }
        }
        for i in 0..FRAME {
            buf[i] = if mute { 0.0 } else { dout[i] / 32768.0 };
        }
    } else {
        for i in 0..FRAME {
            buf[i] = pcm[i] as f32 / 32768.0;
        }
    }
    sink.push(&buf);
}

/// Handle one inbound authenticated control datagram from the server ("CT|" + counter + sealed body).
/// Carries the mute sync (also a keepalive while muted) and the PONG echo of our RTT probe. Rejects
/// replays/out-of-order by the monotonic counter, then decrypts under the live session key in the
/// server→client nonce direction; a bad counter, failed tag, or empty body is silently dropped.
#[allow(clippy::too_many_arguments)]
fn handle_server_ctl(
    app: &AppHandle,
    shared: &Arc<Shared>,
    cipher: &Option<ChaCha20Poly1305>,
    buf: &[u8],
    n: usize,
    loop_start: Instant,
    ctl_recv: &mut u32,
    last_rtt: &mut u32,
    last_rx: &mut Instant,
) {
    let Some(c) = cipher else { return };
    let ctr = u32::from_be_bytes([buf[3], buf[4], buf[5], buf[6]]);
    if !ctr_fresh(*ctl_recv, ctr) {
        return; // replay / out-of-order
    }
    let mut data = buf[7..n].to_vec();
    if c.decrypt_in_place(Nonce::from_slice(&ctl_nonce(CTL_S2C, ctr)), b"", &mut data).is_err()
        || data.is_empty()
    {
        return;
    }
    *ctl_recv = ctr;
    *last_rx = Instant::now();
    match data[0] {
        CT_MUTE => {
            let change = match PhoneMute::parse(&data) {
                Some(phone) => shared.on_mute_report(phone, *last_rx),
                None => Some(shared.suspend_mute(false)),
            };
            if let Some(status) = change {
                let _ = app.emit("remote-mute", status);
            }
        }
        CT_PONG if data.len() >= 9 => {
            let token = u64::from_be_bytes(data[1..9].try_into().unwrap());
            let now = loop_start.elapsed().as_millis() as u64;
            *last_rtt = now.saturating_sub(token) as u32;
        }
        _ => {}
    }
}

/// A live stream already has sealed heartbeats in both directions. Reserve
/// durable HELO counters only for setup and recovery after missing heartbeats.
fn needs_helo(has_key: bool, silence: Duration) -> bool {
    !has_key || silence >= Duration::from_secs(2)
}

fn next_control(ctr: &mut u32) -> Result<u32, String> {
    // Android tracks a signed Int. Restart the worker with a fresh ephemeral
    // instead of ever crossing that peer's counter bound under this key.
    if *ctr >= i32::MAX as u32 {
        return Err("Control sequence exhausted".into());
    }
    *ctr += 1;
    Ok(*ctr)
}

fn send_ping(link: &mut Link, key: &ChaCha20Poly1305, ctr: &mut u32, start: Instant) -> Result<(), String> {
    let mut ping = [0u8; 9];
    ping[0] = CT_PING;
    ping[1..].copy_from_slice(&(start.elapsed().as_millis() as u64).to_be_bytes());
    send_ctl(link, key, next_control(ctr)?, &ping);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn net_loop(
    app: &AppHandle,
    target: &PhoneTarget,
    client_id: &str,
    client_name: &str,
    identity: &StaticSecret,
    shared: &Arc<Shared>,
    stop: &Arc<AtomicBool>,
    sink: &Sink,
) -> Result<(), String> {
    // Opening the output stream does not authorize playback. Also cover every
    // early return (storage, decoder, keyring or network setup failures).
    struct CloseMix<'a>(&'a Shared);
    impl Drop for CloseMix<'_> {
        fn drop(&mut self) {
            self.0.suspend_mute(false);
        }
    }
    let _guard = CloseMix(shared);
    let _ = app.emit("remote-mute", shared.begin_mute(target.attempt));
    sink.reset_voice();
    let expected_key = target.expected()?;
    let mut mismatch = false;
    let session_event = |status, key| {
        let _ = app.emit("session", Session { attempt: target.attempt, status, key });
    };
    let mut link = Link::new(&target.host, target.port)?;

    let mut decoder =
        opus::Decoder::new(48000, opus::Channels::Mono).map_err(|e| format!("opus init: {e}"))?;

    let mut denoiser = rnnoise::Denoiser::new();

    let my_pub: [u8; 32] = PublicKey::from(identity).to_bytes();
    let my_pub_b64 = b64(&my_pub);
    let mut commit = PairCommit::new(&my_pub)?;

    // Fresh ephemeral keypair per session → forward secrecy.
    let mut esk = [0u8; 32];
    getrandom::fill(&mut esk).map_err(|e| e.to_string())?;
    let eph = StaticSecret::from(esk);
    esk.zeroize();
    let eph_pub_b64 = b64(&PublicKey::from(&eph).to_bytes());

    // --- Pairing / session state machine ---------------------------------------------------------
    // pairing      : running PC/PR (first contact or re-pair) until the user's code matched.
    // awaiting_pa  : code matched → PK is (re)sent every second until the phone answers PA
    //                (user tapped Allow), AUTH:PENDING (still waiting) or AUTH:DENIED.
    // !pairing     : HELO keepalive; KEYS → session.
    let mut server_pin: Option<[u8; 32]> = None;
    let mut pairing = true;
    let mut awaiting_pa = false;
    let mut awaiting_since = Instant::now();
    // When the phone last said AUTH:DENIED. Plaintext and spoofable, so it only backs us off for a
    // while instead of silencing us for good; any authenticated progress clears it.
    let mut denied_at: Option<Instant> = None;
    let mut pair_server_pub: Option<[u8; 32]> = None; // candidate during pairing
    let mut pair_sas: Option<String> = None;
    // True while re-pairing a server we've *already* pinned: makes the PS handler show the SAS prompt
    // even though the identity is pinned.
    let mut force_pair = target.verify_move && expected_key.is_none();
    // The timer is armed solely through should_arm_repair, never by a PS or network silence.
    let mut repair_deadline: Option<Instant> = None;
    // When the phone last answered REPAIR, i.e. was reachable and did not know us. It expires:
    // a hint from a minute ago says nothing about now, and leaving it set meant one spoofed packet
    // stayed armed for the whole time the phone was merely asleep. Cleared outright by any
    // authenticated progress — a KEYS, an approval, or the phone saying it is still thinking.
    let mut saw_repair_at: Option<Instant> = None;
    // HELO-auth cipher, derived from the static×static DH once the server identity is pinned/known.
    let mut helo_auth: Option<ChaCha20Poly1305> = None;
    let mut cipher: Option<ChaCha20Poly1305> = None;
    let mut last_keys = String::new(); // "KEYS|salt|eph" of the live session (resends are ignored)

    // HELO counter echoed by the KEYS we adopted; a different, older KEYS is stale.
    let mut adopted_ctr: u64 = 0;
    let mut last_rx = Instant::now(); // last packet that decrypted under the session key

    // The last few HELO counters we sent: a KEYS must echo one of them, which binds the reply to a
    // request we actually made.
    let mut sent_ctrs = [0u64; 4];
    let mut sent_idx = 0usize;

    let mut last_keep = Instant::now() - Duration::from_secs(2);
    let mut last_stats = Instant::now();

    // Strictly-monotonic HELO counter, persisted so it survives restarts and never regresses even if
    // the system clock steps backwards. Seeded above the wall clock so a fresh install starts near "now".
    //
    // Counters are handed out from a block reserved on disk *before* any of them is used. Writing
    // the counter we just sent would be too late: this is the nonce for a Poly1305 tag under the
    // long-term HELO-auth key, so a crash between the send and the write used to let the counter
    // come back and repeat a nonce under a key that outlives the process.
    // Reserved lazily: a connection that never reaches the HELO stage (pairing refused, wrong
    // phone, user cancels) must not burn a block and push the stored mark further from the clock
    // on every attempt. `helo_reserved == helo_ctr` means "nothing reserved yet".
    let mut helo_ctr: u64 = load_helo_ctr()?.max(wall_ms());
    let mut helo_reserved = helo_ctr;

    let mut buf = [0u8; 2048];
    let mut pcm = [0i16; 1920];
    let mut din = [0.0f32; FRAME];
    let mut dout = [0.0f32; FRAME];
    let mut hold = 0i32;

    let loop_start = Instant::now();
    let mut last_rtt: u32 = 0;
    let mut scratch: Vec<u8> = Vec::with_capacity(512); // reused decrypt buffer (no per-frame alloc)
    let mut jb = JitterBuffer::new();
    let mut reset_codec = false;
    let mut last_audio = None;
    let mut pr_ticks: u32 = 0;
    let mut ctl_send: u32 = 0; // our outgoing control counter (client → server)
    let mut ctl_recv: u32 = 0; // highest accepted incoming control counter (server → client)
    let mut bytes: u64 = 0;
    let mut recv_frames: u32 = 0;
    let mut lost_frames: u32 = 0;

    while !stop.load(Ordering::Relaxed) {
        if pairing && !awaiting_pa && commit.expired(Instant::now()) {
            commit = PairCommit::new(&my_pub)?;
            pair_server_pub = None;
            shared.code.lock_safe().clear();
            if pair_sas.take().is_some() {
                let _ = app.emit("sas-expired", target.attempt);
            }
        }
        if last_keep.elapsed() >= Duration::from_secs(1) {
            // Require both a recent REPAIR and a known phone without a live session.
            let saw_repair = saw_repair_at.is_some_and(|t| t.elapsed() < REPAIR_HINT_TTL);
            if should_arm_repair(
                saw_repair,
                server_pin.is_some(),
                cipher.is_some(),
                pairing,
                awaiting_pa,
                repair_deadline.is_some(),
            ) {
                repair_deadline = Some(Instant::now() + REPAIR_GRACE);
            }
            if awaiting_pa && awaiting_since.elapsed() > PK_TIMEOUT {
                // No AUTH:PENDING / PA for a long time: the phone lost the pairing slot (service
                // restarted, slot aged out). Start a fresh commit round so its prompt comes back.
                awaiting_pa = false;
                pairing = true;
                force_pair = true;
                commit = PairCommit::new(&my_pub)?;
                pair_server_pub = None;
                pair_sas = None;
            }
            if denied_at.is_some_and(|t| t.elapsed() < DENIED_BACKOFF) {
                // The phone rejected this device: back off (the UI shows it); a genuine denial keeps
                // answering AUTH:DENIED harmlessly, a spoofed one is outlived by the real phone's answer.
            } else if awaiting_pa {
                // Code matched → keep asking until the phone's user taps Allow (PA) or denies. A code
                // typed meanwhile has nothing to be compared against, so it is dropped here.
                shared.code.lock_safe().clear();
                link.send(format!("PK|{client_id}|{}", commit.encoded).as_bytes());
            } else if pairing {
                pr_ticks = pr_ticks.wrapping_add(1);
                match pair_server_pub {
                    Some(_) if !pr_ticks.is_multiple_of(PR_RECOMMIT_EVERY) => {
                        // Reveal phase: our actual pub + the committed nonce (server checks the commit,
                        // then computes the SAS over pub‖serverPub‖nonce and shows it).
                        link.send(format!("PR|{client_id}|{my_pub_b64}|{}", b64(&commit.nonce)).as_bytes());
                    }
                    _ => {
                        // Commit phase: send H(our pub ‖ nonce) before the server reveals its key. Also
                        // repeated every PR_RECOMMIT_EVERY ticks during the reveal phase (same commit, so
                        // the phone keeps the same code and shows no duplicate prompt).
                        link.send(format!("PC|{client_id}|{client_name}|{}", commit.encoded).as_bytes());
                    }
                }
            } else {
                // Authenticated HELO: "HELO|uuid|name|ephPub|<ctr(8B BE)>|<tag(16B)>".
                if helo_auth.is_none() {
                    if let Some(sp) = server_pin {
                        helo_auth = Some(helo_auth_cipher(identity, &sp));
                    }
                }
                if let Some(ka) =
                    helo_auth.as_ref().filter(|_| needs_helo(cipher.is_some(), last_rx.elapsed()))
                {
                    helo_ctr = next_helo_ctr(wall_ms(), helo_ctr);
                    // Reserve the block containing this counter before the counter leaves the
                    // process. Also covers the very first HELO, where nothing is reserved yet.
                    reserve_helo(helo_ctr, &mut helo_reserved, save_helo_ctr)?;
                    sent_ctrs[sent_idx % sent_ctrs.len()] = helo_ctr;
                    sent_idx += 1;
                    let prefix = format!(
                        "HELO|{client_id}|{client_name}|{eph_pub_b64}|{}",
                        b64(&helo_ctr.to_be_bytes())
                    );
                    let tag = auth_tag(ka, NONCE_HELO, helo_ctr, prefix.as_bytes());
                    link.send(format!("{prefix}|{}", b64(&tag)).as_bytes());
                }
            }
            last_keep = Instant::now();
        }

        if audio_gap_elapsed(&mut last_audio, Instant::now()) {
            sink.reset_voice();
            jb.drop_buffered(); // Keep the replay cursor until a new key is installed.
            reset_codec = true;
        }

        if let Some(c) = &cipher {
            let (expired, command) = shared.poll_mute(Instant::now());
            if let Some(status) = expired {
                sink.reset_voice();
                jb.drop_buffered();
                reset_codec = true;
                let _ = app.emit("remote-mute", status);
            }
            if let Some(body) = command {
                jb.drop_buffered();
                reset_codec = true;
                send_ctl(&mut link, c, next_control(&mut ctl_send)?, &body);
            }
        }

        // User-entered SAS: verify it locally against our computed value. Only consumed once we have
        // a value to compare against, so a code typed during a nonce rotation is not silently lost.
        if pair_sas.is_some() {
            let typed = {
                let mut g = shared.code.lock_safe();
                let c = g.clone();
                g.clear();
                c
            };
            if !typed.is_empty() {
                if let (Some(expected), Some(spub)) = (pair_sas.as_ref(), pair_server_pub) {
                    if &typed == expected {
                        save_pin_id(&spub)?;
                        server_pin = Some(spub);
                        helo_auth = None; // new pinned identity → re-derive the HELO-auth key
                        repair_deadline = None;
                        force_pair = false;
                        pair_sas = None;
                        awaiting_pa = true; // PK until the phone's user allows us
                        awaiting_since = Instant::now();
                        denied_at = None;
                        link.send(format!("PK|{client_id}|{}", commit.encoded).as_bytes());
                        let _ = app.emit("auth", AUTH_PENDING);
                    } else {
                        // Wrong code → rotate the nonce and restart the commit→reveal round so the
                        // phone shows a *fresh* code to compare.
                        commit = PairCommit::new(&my_pub)?;
                        pair_server_pub = None; // force a new PC (new commit) → new PS → new SAS
                        pair_sas = None;
                        let _ = app.emit("sas-bad", ());
                    }
                }
            }
        }

        // Re-pair escalation (the only path that prompts for a pinned identity). If a known server
        // hasn't produced a session key before the grace deadline, treat it as "server forgot us"
        // and run a fresh commit→reveal round so the user can compare a new SAS.
        if let Some(deadline) = repair_deadline {
            if cipher.is_some() {
                repair_deadline = None;
            } else if !pairing && !awaiting_pa && Instant::now() >= deadline {
                pairing = true;
                force_pair = true; // re-pairing a *pinned* server → show the SAS despite the pin
                commit = PairCommit::new(&my_pub)?;
                pair_server_pub = None; // start with PC so the server opens a pairing for us
                pair_sas = None;
                repair_deadline = None;
            }
        }

        if last_stats.elapsed() >= Duration::from_secs(1) {
            let total = u64::from(recv_frames) + u64::from(lost_frames);
            let loss = if total > 0 { lost_frames as f32 / total as f32 } else { 0.0 };
            let _ = app.emit("stats", Stats { kbps: (bytes * 8 / 1000) as u32, loss, ping: last_rtt });
            // Loss report + RTT probe ride the authenticated CT channel. The PONG the server sends
            // back is also our liveness signal, so this runs whether or not audio flows.
            if let Some(c) = &cipher {
                send_ctl(
                    &mut link,
                    c,
                    next_control(&mut ctl_send)?,
                    &[CT_LOSS, ((loss * 100.0).round() as i64).clamp(0, 100) as u8],
                );
                send_ping(&mut link, c, &mut ctl_send, loop_start)?;
            }
            bytes = 0;
            recv_frames = 0;
            lost_frames = 0;
            last_stats = Instant::now();
        }

        // Session liveness: nothing decrypted for SESSION_TIMEOUT → the server is gone, restarted, or
        // forgot/revoked us. Drop the key and fall back to bootstrap: HELO keeps going, and a server
        // that still knows us answers KEYS while one that doesn't answers REPAIR (honored again now).
        // `last_keys` and the control counters are kept: if the server still holds the same session
        // (asymmetric loss), the next KEYS re-adopts it with the counters continuing, so its replay
        // filter keeps accepting our CTs. A different KEYS starts a fresh nonce space (below).
        if cipher.is_some() && last_rx.elapsed() > SESSION_TIMEOUT {
            cipher = None;
            let _ = app.emit("remote-mute", shared.suspend_mute(false));
            // Replies to probes sent before the timeout cannot revive the mix.
            sent_ctrs.fill(0);
            sink.reset_voice();
            // Keep the sequence cursor: the key is unchanged, and the server may still hold this
            // very session (the asymmetric-loss case below re-adopts it). Rewinding here would let
            // a recorded frame from earlier in the same key be played again.
            jb.drop_buffered();
            // Our own socket may be the dead half (desktop changed interface/IP): start it afresh.
            link.rebind();
            session_event("lost", None);
        }

        let n = match link.sock.recv(&mut buf) {
            Ok(n) => n,
            Err(_) => continue, // timeout
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let pkt = &buf[..n];

        // Authenticated control from the server: "CT|" + counter(4 BE) + sealed [type, payload…].
        if n >= 7 && &pkt[..3] == b"CT|" {
            let was_muted = shared.muted.load(Ordering::Relaxed);
            handle_server_ctl(
                app,
                shared,
                &cipher,
                &buf,
                n,
                loop_start,
                &mut ctl_recv,
                &mut last_rtt,
                &mut last_rx,
            );
            if was_muted != shared.muted.load(Ordering::Relaxed) {
                sink.reset_voice();
                jb.drop_buffered();
                reset_codec = true;
            }
            continue;
        }

        // "KEYS|<salt>|<serverEphPub>|<ctr>|<tag>" — the server's answer to our authenticated HELO.
        // The tag (HELO-auth key, nonce NONCE_KEYS ‖ ctr) is checked BEFORE any DH, and ctr must be a
        // HELO counter we actually sent. A genuine new KEYS is adopted immediately: the server has
        // already switched to it, and only the genuine server can produce one.
        if pkt.starts_with(b"KEYS|") {
            let (Some(ka), Some(sp)) = (&helo_auth, server_pin) else { continue };
            if !matches_phone(expected_key.as_ref(), &sp) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(pkt) else { continue };
            let Some((aad, tag_b64)) = text.rsplit_once('|') else { continue };
            let Some(tag) = unb64_n::<16>(tag_b64) else { continue };
            let mut f = aad.split('|').skip(1);
            let salt = f.next().and_then(unb64);
            let es = f.next().and_then(unb64_32);
            let ctr = f.next().and_then(unb64_n::<8>).map(u64::from_be_bytes);
            let (Some(salt), Some(es), Some(ctr)) = (salt, es, ctr) else { continue };
            if ctr == 0
                || !sent_ctrs.contains(&ctr)
                || !auth_tag_ok(ka, NONCE_KEYS, ctr, aad.as_bytes(), &tag)
            {
                continue; // stale, forged, or not a reply to us
            }
            // A stable link can run for hours without HELO. Retire this request
            // and its predecessors now rather than waiting for window eviction.
            for sent in &mut sent_ctrs {
                if *sent <= ctr {
                    *sent = 0;
                }
            }
            let Some(body) = aad.rsplit_once('|').map(|(b, _)| b) else { continue };
            let same_session = body == last_keys;
            if same_session && cipher.is_some() {
                continue; // the server re-sends KEYS on every HELO of the same session
            }
            if !same_session && ctr <= adopted_ctr {
                continue; // a genuine but older KEYS replayed inside the counter window → not newer
            }
            let Some(newc) = session_cipher(&eph, identity, &es, &sp, &salt) else { continue };
            let _ = app.emit("remote-mute", shared.suspend_mute(!same_session));
            cipher = Some(newc);
            last_keys = body.to_string();
            adopted_ctr = ctr;
            last_rx = Instant::now();
            sink.reset_voice();
            reset_codec = true;
            recv_frames = 0;
            lost_frames = 0;
            bytes = 0;
            // A genuinely new key starts a new sequence space, so the cursor resets with it. A
            // re-adopted *same* session keeps its cursor — see `drop_buffered`.
            if same_session {
                jb.drop_buffered();
            } else {
                jb.reset();
            }
            if !same_session {
                ctl_send = 0; // fresh key → fresh control nonce space on both sides
                ctl_recv = 0;
            }
            pairing = false;
            awaiting_pa = false;
            denied_at = None;
            repair_deadline = None;
            saw_repair_at = None;
            // Confirm the endpoint before another computer can take an
            // unconfirmed slot during the normal one-second heartbeat interval.
            if let Some(c) = &cipher {
                send_ping(&mut link, c, &mut ctl_send, loop_start)?;
            }
            session_event("up", Some(b64(&sp)));
            continue;
        }

        // Pairing / bootstrap control messages (only meaningful before a session exists).
        if cipher.is_none() {
            // Server reveals its long-term pub. If we've pinned this identity before, go straight to a
            // session (no code); otherwise show the SAS for first-time pairing.
            if pkt.starts_with(b"PS|") {
                if awaiting_pa || !pairing {
                    continue; // we're past the reveal; a late PS changes nothing
                }
                if let Some(spub) = std::str::from_utf8(&pkt[3..]).ok().and_then(unb64_32) {
                    if !matches_phone(expected_key.as_ref().or(server_pin.as_ref()), &spub) {
                        if !mismatch {
                            session_event("mismatch", None);
                            mismatch = true;
                        }
                        continue;
                    }
                    if mismatch {
                        mismatch = false;
                        session_event("connecting", None);
                    }
                    pair_server_pub = Some(spub);
                    if !force_pair && is_pinned(&spub)? {
                        // Known phone: wait for authenticated KEYS, or REPAIR if we were forgotten.
                        server_pin = Some(spub);
                        helo_auth = None; // (re)derive the HELO-auth key for this identity
                        pairing = false;
                    } else {
                        pair_sas = Some(sas(&my_pub, &spub, &commit.nonce));
                        // Repeated PC replies also refresh the current dialog's liveness.
                        let _ = app.emit("sas-needed", fingerprint(&spub));
                    }
                }
                continue;
            }
            if pkt == MSG_PAIR_APPROVED {
                if awaiting_pa {
                    awaiting_pa = false;
                    pairing = false; // switch to the session HELO flow (with ephemerals)
                    denied_at = None;
                    saw_repair_at = None; // the phone just approved us; it plainly knows us
                    let _ = app.emit("auth", AUTH_APPROVED);
                }
                continue;
            }
            if pkt == MSG_BUSY {
                // Another confirmed client holds the phone: not a forgotten pairing, so don't escalate.
                repair_deadline = None;
                saw_repair_at = None;
                let _ = app.emit("auth", AUTH_BUSY);
                continue;
            }
            if pkt.starts_with(b"AUTH:") {
                if let Ok(s) = std::str::from_utf8(pkt) {
                    if s == AUTH_DENIED {
                        denied_at = Some(Instant::now()); // back off; keep the current phase
                    } else if s == AUTH_PENDING && awaiting_pa {
                        awaiting_since = Instant::now(); // the phone still holds our pairing
                        denied_at = None;
                        saw_repair_at = None; // talking to us about *this* pairing, not amnesia
                    }
                    let _ = app.emit("auth", s.to_string());
                }
                continue;
            }
            // Server says it forgot us (e.g. reinstalled). REPAIR is unauthenticated plaintext, so it
            // never acts destructively on its own: it only *shortens* the pinned-server grace timer;
            // the genuine server's KEYS still races to clear it, and the pin changes only after the
            // user confirms a new code.
            if pkt == MSG_REPAIR {
                // Only ever *shorten* a grace timer that the pinned-server path already armed.
                // `map`, not `map_or`: with `map_or` a `None` deadline became `Some(soon)`, so a
                // single spoofed plaintext packet could raise a re-pair prompt out of nothing —
                // exactly what PROTOCOL.md says REPAIR must never be able to do on its own.
                if !pairing && !awaiting_pa {
                    saw_repair_at = Some(Instant::now()); // the phone is here and has forgotten us
                    let soon = Instant::now() + Duration::from_secs(2);
                    repair_deadline = repair_deadline.map(|d| d.min(soon));
                }
                continue;
            }
            continue; // nothing else expected before the session key exists
        }

        // Audio: [PKT_AUDIO][seq BE u32][sealed frame]. Anything else here is a plaintext bootstrap
        // message that is meaningless while a session is live.
        if n <= AUDIO_HDR || buf[0] != PKT_AUDIO {
            continue;
        }

        let seq = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
        let Some(c) = &cipher else { continue };

        // Cheap pre-decrypt drop of replays/dupes — a flood of stale/duplicate seqs costs no decrypt.
        // (The first frame of a session sets the cursor; an earlier one overtaken on the wire is a
        // single 10 ms late frame and is dropped like any other.)
        if jb.contains(seq) || jb.behind_cursor(seq) {
            continue;
        }

        // Decrypt with the live key (nonce derived from the plaintext seq).
        let mut nonce = [0u8; 12];
        nonce[0] = NONCE_AUDIO;
        nonce[8..].copy_from_slice(&seq.to_be_bytes());
        scratch.clear();
        scratch.extend_from_slice(&buf[AUDIO_HDR..n]);
        if c.decrypt_in_place(Nonce::from_slice(&nonce), b"", &mut scratch).is_err() {
            continue; // not ours (stale key after a re-key, or garbage) → drop
        }
        last_rx = Instant::now();

        last_audio = Some(last_rx);
        bytes += n as u64;
        sink.mark_phone_active();
        if reset_codec {
            decoder.reset_state().map_err(|e| format!("opus reset: {e}"))?;
            denoiser = rnnoise::Denoiser::new();
            hold = 0;
            reset_codec = false;
        }
        // Move the plaintext into the buffer with a recycled Vec (no per-frame heap alloc).
        let mut slot = jb.take_free();
        std::mem::swap(&mut scratch, &mut slot);
        jb.insert(seq, slot);

        let denoise = shared.denoise.load(Ordering::Relaxed);
        let gate = shared.vad();
        let muted = shared.muted.load(Ordering::Relaxed);

        // Drain in strict sequence order, emitting every frame we can (real / FEC / PLC).
        jb.drain(&mut decoder, &mut pcm, &mut recv_frames, &mut lost_frames, |frame| {
            emit_pcm(sink, &mut denoiser, frame, denoise, gate, muted, &mut hold, &mut din, &mut dout);
        });
    }

    // Authenticated clean-shutdown notice. If a session never came up there's no key to send under;
    // the server simply times the endpoint out.
    if let Some(c) = &cipher {
        send_ctl(&mut link, c, next_control(&mut ctl_send)?, &[CT_BYE]);
    }
    // No counter flush here on purpose. The reservation is written *before* the counter that needs
    // it leaves the process (see the HELO branch), so the mark on disk is always at or above every
    // counter this run used, and a flush on the way out would be a no-op that only looked reassuring
    // — it would do nothing for the case that matters, which is not reaching this line at all.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_media_pause_expires_once_even_with_a_live_control_channel() {
        let start = Instant::now();
        let mut last = Some(start);
        assert!(!audio_gap_elapsed(&mut last, start + Duration::from_millis(480)));
        assert!(audio_gap_elapsed(&mut last, start + Duration::from_millis(500)));
        assert!(!audio_gap_elapsed(&mut last, start + Duration::from_secs(2)));
    }

    #[test]
    fn stable_sessions_only_need_sealed_heartbeats() {
        assert!(needs_helo(false, Duration::ZERO));
        assert!(!needs_helo(true, Duration::from_millis(1999)));
        assert!(needs_helo(true, Duration::from_secs(2)));
        let helo_per_hour =
            (0..3600).filter(|second| needs_helo(*second != 0, Duration::from_secs(1))).count();
        assert_eq!(helo_per_hour, 1);
    }

    #[test]
    fn control_counter_cannot_wrap_or_exceed_the_phone_limit() {
        let mut ctr = i32::MAX as u32 - 1;
        assert_eq!(next_control(&mut ctr).unwrap(), i32::MAX as u32);
        assert!(next_control(&mut ctr).is_err());
    }

    #[test]
    fn unanswered_code_is_rotated_before_the_phone_reopens_a_round() {
        let public = [7; 32];
        let first = PairCommit::new(&public).unwrap();
        assert!(!first.expired(first.started + Duration::from_secs(54)));
        assert!(first.expired(first.started + Duration::from_secs(55)));
        let next = PairCommit::new(&public).unwrap();
        assert_ne!(first.nonce, next.nonce);
        assert_ne!(first.encoded, next.encoded);
        assert_eq!(next.encoded, b64(&sha256(&[public.as_slice(), next.nonce.as_slice()].concat())));
    }

    #[test]
    fn another_trusted_key_cannot_replace_the_expected_phone() {
        let a = [1u8; 32];
        let b = [2u8; 32];
        let mut target = PhoneTarget {
            host: "192.0.2.1".into(),
            port: 50005,
            attempt: 1,
            expected_key: Some(b64(&a)),
            verify_move: false,
        };
        let expected = target.expected().unwrap();
        assert!(matches_phone(expected.as_ref(), &a));
        assert!(!matches_phone(expected.as_ref(), &b));
        target.expected_key = Some("invalid".to_owned());
        assert!(target.expected().is_err());
        target.expected_key = None;
        assert!(matches_phone(target.expected().unwrap().as_ref(), &b));
    }

    #[test]
    fn helo_reservation_is_not_published_if_the_store_fails() {
        let mut upper = 100;
        assert!(reserve_helo(100, &mut upper, |_| Err("disk full".into())).is_err());
        assert_eq!(upper, 100);
        reserve_helo(100, &mut upper, |_| Ok(())).unwrap();
        assert_eq!(upper, 100 + HELO_RESERVE);
        reserve_helo(101, &mut upper, |_| panic!("already reserved")).unwrap();
        assert!(reserve_helo(i64::MAX as u64, &mut upper, |_| panic!("overflow")).is_err());
    }
}
