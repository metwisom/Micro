# Micro wire protocol

Transport: **UDP**. Android is the **server**, the desktop app (Windows / macOS / Linux) is the
**client**. Default port: **50005**.

```
desktop ──HELO──▶ phone      authenticated registration and recovery, at 1 s intervals
desktop ◀─KEYS── phone      authenticated session parameters (reply to every HELO)
desktop ──CT───▶ phone      sealed control including the 1 s PING and loss report
desktop ◀─CT──── phone      sealed control: mute sync / pong
desktop ◀─audio─ phone      sealed Opus frames, while an authenticated HELO/CT was seen < 3 s ago
```

## Audio settings
| Field        | Value                     |
|--------------|---------------------------|
| Codec        | Opus (VOIP mode; CELT-only in "low latency" mode) |
| Sample rate  | 48000 Hz                  |
| Channels     | 1 (mono)                  |
| Frame size   | 480 samples = 10 ms       |
| Bitrate      | 32 kbps (28 / 24 kbps under reported loss > 5 % / > 15 %) |

> **Normative constants** — duplicated in both implementations and locked by `ProtocolConstantsTest`
> (Android) and `protocol_constants_locked` (Rust); change both sides together:
> port `50005`, sample rate `48000`, frame `480` samples, client timeout `3000 ms`;
> CT type tags `MUTE=1 BYE=2 LOSS=3 PING=4 PONG=5`;
> AEAD nonce `byte0`: audio `0` / control `1` / HELO tag `2` / KEYS tag `3`;
> control nonce `byte1` = direction `S2C=1 C2S=2`; DSCP ToS `0xB8` (EF); audio datagram type byte `0x00`;
> bootstrap replies `REPAIR`, `BUSY`, `PA`, `AUTH:PENDING`, `AUTH:DENIED`.

## Cryptography
Both sides hold a **long-term X25519 identity** (Android: sealed with an Android Keystore AES-GCM
key; desktop: OS secret store). Keys are pinned at pairing (TOFU after the SAS check).

| Purpose | Key | AEAD | Nonce (12 bytes) |
|---|---|---|---|
| Audio frames | session key | ChaCha20-Poly1305 | `byte0=0`, bytes 8..11 = seq (BE) |
| Control `CT` | session key | ChaCha20-Poly1305 | `byte0=1`, `byte1=dir`, bytes 8..11 = counter (BE) |
| `HELO` tag | HELO-auth key | ChaCha20-Poly1305 tag only | `byte0=2`, bytes 4..11 = HELO counter (BE) |
| `KEYS` tag | HELO-auth key | ChaCha20-Poly1305 tag only | `byte0=3`, bytes 4..11 = HELO counter (BE) |

- **HELO-auth key** = `HKDF-SHA256(ikm = DH(static_client, static_server), salt = ∅, info = "micro-helo-v1")`.
  It depends only on the two pinned identities, so only the genuine paired pair can compute it. The
  server caches it per client.
- **Session key** = `HKDF-SHA256(ikm = DH(eph_client, eph_server) ‖ DH(static_client, static_server),
  salt = <16 random bytes from KEYS>, info = "micro-session")`. Ephemeral×ephemeral gives forward
  secrecy; static×static gives authentication. Both sides refuse a non-contributory (low-order) DH.
- All control counters are strictly increasing per direction; the receiver rejects anything not above
  the last accepted value (replay). Counters restart at 0 with every new session key on both sides.
- Cross-implementation known-answer vectors (SAS, HKDF, audio AEAD, HELO tag, KEYS tag, sealed CT)
  are asserted by `CryptoSessionTest.kt` and the `crypto.rs` tests; they were computed by a third stack
  (Node/OpenSSL).

## Packet formats

### Session (paired devices)
- **`HELO|<uuid>|<clientName>|<clientEphPub>|<ctr>|<tag>`** (desktop → phone, during setup and recovery). `<uuid>` =
  stable client id; `<clientName>` = label (`|` never appears in it); `<clientEphPub>` = the client's
  fresh X25519 ephemeral for this session (base64); `<ctr>` = 8-byte big-endian **strictly
  monotonic** counter (persisted client-side, seeded from epoch ms, never regresses even across a
  clock step; base64); `<tag>` = 16-byte tag over the packet prefix `HELO|…|<ctr>` under the
  HELO-auth key. The desktop reserves a block **on disk before using any counter in it**.
  It flushes and atomically replaces the upper bound. An unreadable or damaged counter file
  or a failed reservation stops the connection before another HELO is sent.

  After verifying the tag, Android checks the counter against the saved high-water mark
  for the client's pinned public key. An older installation's per-uuid mark also serves as a
  floor during migration. The receiver flushes a new mark, atomically replaces the old file,
  and syncs its directory before issuing a fresh KEYS reply. A failed operation suppresses
  the reply. Removing a client and pairing the same key again preserves the mark.

  For an *exactly repeated* counter, the server can **re-send the stored reply byte for byte**.
  It never computes a fresh tag for the repeat. This cache is lost on service restart and
  replies are rate-limited to one per 500 ms per client. The body a fresh tag would cover belongs
  to whichever session is live now, not to the counter being answered, so re-tagging would put a
  second Poly1305 tag under the same (key, counter) nonce over a different message the moment the
  live session had moved on. The stored answer is also rate-limited, so one recorded `HELO` cannot
  be turned into a send loop. The reply rebinds nothing: the tag already proved the sender, and the repeat is how
  a genuine client asks again after its `KEYS` was lost. Staying silent instead let an on-path relay
  that had won the binding with its own copy of that HELO keep it, because the real client could
  never be answered.
  Replies: `KEYS` (below); `REPAIR` if the uuid is not pinned/approved (run pairing); `BUSY` if another
  confirmed client is streaming right now (the newcomer must not mistake this for a lost pairing).
  A `HELO` is never answered `AUTH:DENIED`: Deny refuses pairings, not authenticated sessions.
- **`KEYS|<salt>|<serverEphPub>|<ctr>|<tag>`** (phone → desktop, in reply to every accepted HELO).
  `<salt>` = 16 random bytes and `<serverEphPub>` = the server ephemeral, both base64, generated once
  per session; `<ctr>` = the HELO counter being answered; `<tag>` = 16-byte tag over
  `KEYS|<salt>|<serverEphPub>|<ctr>` under the HELO-auth key (nonce byte0 = 3, so it never collides
  with the HELO tag under the same key and counter). The client checks the tag **before any DH** and
  that `<ctr>` is one of its last four outstanding HELO counters. Each verified response retires
  its counter and earlier requests. A connection timeout clears all outstanding requests. A KEYS whose
  `salt|eph` differ from the live session is adopted immediately if its `<ctr>` is newer than the one
  the live session was adopted with — the server has already switched to it, and only the genuine
  server can produce it (an older genuine KEYS replayed inside the counter window is not newer and is
  ignored). A repeat of the live session's KEYS is ignored; after a client-side liveness drop the same
  session is re-adopted with its control counters continuing (the server never reset them).
- **Bootstrapping a paired desktop.** A new connection does not know which phone it reached until the
  phone reveals its identity, so it still opens with `PC`; the phone answers `PS` to every `PC`
  (the identity is public) but hands the pairing slot only to one uuid at a time. The one exception
  is a uuid the user has denied this run *and* that is not already trusted: that gets
  `AUTH:DENIED`. A denied but trusted uuid still gets `PS`, so it can go on to `HELO`. A pinned
  identity in `PS` sends the desktop straight to `HELO`; an unknown one runs the pairing below.
- **The pairing slot expires twice over**: 10 s after the last progress *and*, unconditionally, 60 s
  after it was opened. The second bound is what stops one unauthenticated host from re-sending `PC`
  just inside the idle timeout — roughly one packet every 9 s — and locking every other device on the
  LAN out of pairing indefinitely. A genuine pairing is a person reading four digits; a minute is
  ample. Expiry alone is not enough, because the flooder is also the one still sending and would
  retake the slot with its next packet, so handovers are additionally rate-limited to one per 10 s.
  That decision takes no field from the datagram — an earlier version keyed a cool-down on the uuid,
  which the sender chooses, and rotating it defeated the cool-down entirely. This bounds churn; it
  does not make the slot un-occupiable (see SECURITY.md).
- **`CT|<ctr(4 BE)><sealed>`** — the whole post-pairing control channel. The body is sealed under the
  session key in a nonce space disjoint from audio and decodes to `<type><payload…>`:

  | type | name | direction | payload |
  |-----:|------|-----------|---------|
  | 1 | `MUTE` | both | 15 bytes in v2.1, 1 byte in v2.0. See the MUTE section below. |
  | 2 | `BYE`  | client → server | — (clean shutdown; drops the session) |
  | 3 | `LOSS` | client → server | 1 byte packet-loss % `0–100` (tunes Opus FEC/bitrate) |
  | 4 | `PING` | client → server | 8-byte token (server replies with a `PONG`) |
  | 5 | `PONG` | server → client | 8-byte token echo (RTT probe **and** the client's liveness signal) |

  On the server, a successfully opened CT **authenticates the sender's endpoint as the audio target**.
  Once a client is confirmed, the target moves only via such a CT or via the bound client's own
  authenticated HELO carrying a new ephemeral (its restart / new port); anyone else's HELO gets `BUSY`,
  and a CT that would steal a live endpoint is ignored without consuming its counter.
- **Audio** (phone → desktop): `byte 0` = `0x00` (type — every other message starts with an ASCII
  letter, so the two can never be confused), `byte 1..4` = sequence (BE uint32), `byte 5..N` = sealed
  10 ms Opus frame. The client drops duplicates/late frames before decrypting, decodes strictly in
  order, recovers a single loss from the next packet's in-band FEC and conceals older gaps with PLC
  (max 5 frames per gap). A larger gap skips directly to the new frame but still counts all missed
  sequence numbers in the loss report. A deliberate pause keeps the replay floor and resumes loss
  accounting at the first new authenticated frame. While the desktop is muted nothing is played whatever
  arrives — the desktop's "Muted" is enforced locally, not only requested from the phone.

  The sequence space belongs to the **key**, so the output cursor is rewound only when a genuinely
  new key is adopted. A session that was declared lost and later re-adopted unchanged (the
  asymmetric-loss case below) keeps its cursor: rewinding it there would accept every frame of that
  key's sequence range a second time, which is exactly what a recorded-datagram replay needs.

### Liveness

The desktop sends an authenticated `PING` immediately after adopting `KEYS`. This confirms
the endpoint without waiting for the first periodic heartbeat. Once per second it sends
`LOSS` and `PING`, including during mute. The phone replies with `PONG` in the same session.

- **Server.** After 3 s without an authenticated HELO or CT, the receiver drops the
  session. The deadline is checked before dispatching an incoming datagram and on
  receive timeouts, including when the recorder is unavailable. Reconnection after
  expiry requires fresh keys. After a network timeout the default recorder can
  stay open for another 5 s to allow recovery. During this interval the phone discards
  any frames it reads without a live client. A pinned input stops immediately.
  An authenticated `BYE` ends capture without this grace period on every input.
  While idle the phone releases the CPU wake lock and keeps a Wi-Fi multicast lock
  for discovery. The receiver waits for packets, local changes or the next deadline.
- **Client.** Authenticated audio and control packets refresh liveness. After 2 s
  of silence, the desktop resumes sending `HELO` once per second to recover a missing
  or changed session. At the 5 s timeout it closes the mix, retires outstanding
  challenges, drops the active key and reopens its UDP socket. A new authenticated
  `KEYS` response is required. If the phone kept the session alive during one-way
  loss, the desktop retains its audio cursor, mute operation IDs and control counters
  when readopting that key. A new session key resets all three.
- **Storage.** A stable session uses CT heartbeats alone. Each fresh HELO still
  requires a durable counter reservation on the phone before a new KEYS tag can
  be issued. Repeated HELO messages from a v2.0 client remain supported.
- **Counter limits.** The server rekeys before audio sequence 2,000,000,000
  (about 231 days at 100 frames/s). The desktop restarts with a fresh ephemeral
  before the outgoing control counter exceeds the phone's signed 32-bit range.
- **Socket recovery.** The desktop also recreates its connected UDP socket after
  five consecutive send failures, allowing recovery after a local IP change.

### MUTE commands and reports

Version 2.1 extends the sealed `MUTE` body. Lengths include the type byte. Both
directions use the same 16-byte layout. Integers are unsigned and big-endian.

| Offset | Bytes | Desktop command | Phone report |
| --- | ---: | --- | --- |
| 0 | 1 | Type `1` | Type `1` |
| 1 | 1 | Requested state, `1` for mute or `0` for unmute | Effective state, `1` while blocked |
| 2 | 1 | Extension version `1` | Extension version `1` |
| 3 | 4 | Operation ID, starting at 1 per session key | Highest processed operation ID, initially 0 |
| 7 | 8 | Phone revision observed when the user clicked | Current phone revision |
| 15 | 1 | Always `0` | `0` confirmed, `1` loading or saving, `2` storage failure |

The transport CT counter advances for every datagram. A retry uses a fresh CT
counter but repeats the original operation ID and expected revision. The phone
applies a given operation at most once. A duplicate receives the current report.
The phone accepts an unmute only against its current revision and with no write
or restore pending. A superseded operation is acknowledged even if rejected.
An explicit mute takes priority and can invalidate an unmute already in transit.

The phone persists changes on a serial worker and blocks audio while restoring
or writing the setting. A missing file on first launch means unmuted. Storage
errors keep transmission blocked. Reports are generated by the network receiver,
independently of microphone capture. A new session or a change starts a burst of
four reports at 250 ms intervals. Reports then continue every 500 ms. A command
can trigger another report at most once per 250 ms when the state is unchanged.

The desktop starts with both outputs closed. A confirmed report from the current
session is required before playback is available. While a command awaits a durable
result, the desktop keeps the mix closed and retries the command every second.
The acknowledgement ID links the report to the operation, so a newer phone mute
stands even if the earlier unmute response was lost. The UI also sends its connection
attempt and local snapshot revision with the click. A stale snapshot cannot unmute.

After 2.5 s without a valid mute report the desktop closes both outputs, even if
PONGs continue. Losing the session or replacing the worker also closes both outputs.
The next confirmed report is required to resume. An unconfirmed unmute is replaced
with a protective mute. Only a mute can be carried into a new session. Brief gaps
below this status timeout leave the current mix running.

**Compatibility with v2.0.** Pairing, HELO, KEYS, voice audio and the existing CT
type numbers remain compatible. A v2.0 phone reports the two-byte body
`[1, muted]`. A v2.1 desktop can mute that phone and requires unmuting on the
phone. A v2.1 phone accepts a two-byte mute from a v2.0 desktop and ignores a
two-byte unmute. The old desktop reads the first two bytes of extended reports
and cannot display the new pending/error states. Upgrade both ends for remote
unmute, revision checks and consistent status of local music.

### Resilience (Opus FEC)
Android encodes with in-band FEC; each packet carries a low-bitrate copy of the previous frame.
libopus only codes that redundancy when its expected-loss setting is > 0, so the server floors the
client-reported loss at **5 %** (cap 30 %) whenever FEC is enabled — FEC is on from the first
packet, not only after loss has already been measured. Independently of FEC, the bitrate steps down
to 28 / 24 kbps when the reported loss exceeds 5 % / 15 %. DTX is deliberately **not** used: the
client's adaptive jitter buffer treats a sender pause as an underrun, so a constant 100 pps stream
is the stable choice.

### QoS
Both sockets set the IP ToS byte to **0xB8 (DSCP EF)**, which Wi-Fi WMM maps to the voice access
category (AC_VO). (The desktop side is best effort — Windows ignores IP_TOS without the QoS API.)

## Pairing — SAS with commitment, authorized on both ends
First contact runs a commitment-protected handshake so a short code actually authenticates the keys
(defeats MITM), and **both** humans/devices must agree before anything is trusted:

```
desktop ──PC|uuid|name|H(clientPub‖nonce)─▶ phone   commit (hash of client pub + fresh nonce), 1/s
desktop ◀──PS|<serverPub>─────────────────  phone   server reveals its long-term pub
desktop ──PR|uuid|<clientPub>|<nonce>─────▶ phone   reveal; server checks H == commit, computes the SAS,
                                                    shows it (dialog + notification) with Deny / Later / Allow
        user types the phone's code into the desktop; the desktop compares it to its own SAS
desktop ──PK|uuid|commit───────────────────▶ phone   "code matched", repeated every 1 s until answered
desktop ◀──AUTH:PENDING───────────────────  phone   code confirmed on the desktop; waiting for Allow
        user taps Allow on the phone (the button is enabled only after PK arrived)
desktop ◀──PA─────────────────────────────  phone   pinned + approved → desktop switches to HELO
desktop ◀──AUTH:DENIED────────────────────  phone   user tapped Deny (for the rest of this run)
```

- **SAS** = `u32be(d[0..4]) % 10000` as 4 ASCII digits, `d = SHA256("MICRO-SAS-v1" ‖ clientPub ‖
  serverPub ‖ clientNonce)`, computed identically on both sides. The nonce is fresh per attempt and
  committed to in `PC`, so a MITM can't grind keys/nonce to force a match → MITM success ≈ 1/10000.
  The reduction takes 32 bits, not 16: folding 65536 values into 10000 gave the low 5536 codes seven
  preimages each and the rest six, which made the bound ~7% optimistic. Over 2^32 the residual bias
  is ~2e-6. Both implementations must reduce identically — the KAT vector pins it.
- **Order of authorization**: the desktop verifies the code first and only then sends `PK`; the phone
  enables **Allow** only after `PK` — so the person tapping Allow has already seen the desktop accept
  the code. A wrong entry emits `sas-bad` on the desktop, rotates the nonce and restarts `PC`→`PR`;
  the phone shows a new code and any earlier Allow is void. The optional third field of `PK`
  echoes the base64 commitment from `PC` so delayed confirmations cannot confirm a later
  round. Legacy clients send `PK|uuid`. Android also checks the local dialog round and its
  expiry at decision time. A live matching `PK` after Allow completes approval.
  Android commits the device ID, name, key and decision on the old counter floor in
  a single preference file before sending `PA`. A failed write keeps the sender
  closed. Revocation can block the sender even while that write is in progress.
- **Key substitution guard**: once a client key was revealed for the in-flight pairing, a later `PR`
  for the same uuid must present the same key; a `PC` for a *different* uuid can't interrupt an
  in-flight pairing (10 s TTL). A bare `PK` for an unknown uuid does nothing; a `PK` for an already
  pinned + approved uuid is answered `PA` idempotently (lost reply).
- **Deny** rejects further *pairing attempts* for that uuid for the rest of the service run
  (`PC`/`PR`/`PK` → `AUTH:DENIED`). A uuid that is already pinned and approved is the exception for
  `PC`: it still receives `PS`, because every connection has to open with `PC` to learn which phone
  it reached, and an authenticated `HELO` is never refused. So a LAN host spoofing a pairing prompt
  under a trusted uuid — the uuid travels in plaintext — cannot get that device locked out when
  the user, correctly, taps Deny. Revoking a trusted device is done by deleting it in Settings. The
  desktop shows a denial and backs off for 5 s between attempts (the reply is plaintext, so it is
  never treated as final). **Later** hides the current pairing stage. A new stage or a new commitment
  may bring it back. Repeated requests for the same stage stay hidden. The 10 s idle limit and 60 s absolute limit
  also apply during approval. Before code verification, the desktop rotates its commitment
  after 55 s and clears the old input. While waiting for `PS`/`PR` to be honored, every fifth
  keepalive is a `PC` again, so a desktop whose `PR` is being ignored (another uuid holds the slot)
  picks the slot up as soon as it frees. A desktop that gets no `AUTH:PENDING`/`PA` for 20 s assumes
  the phone lost the pairing slot and starts a fresh commit round (new code). Deleting a trusted
  device on the phone blocks further audio and initiates cleanup of its live session.
- On success both sides **pin** each other's long-term key. Re-pairing a pinned phone is gated by a
  grace timer, and arming it needs **both** halves: `REPAIR` as evidence that the phone is reachable
  and does not know us, and local state as the sanity check (a pin held, no session up, not already
  pairing or waiting for Allow). Only the timer's expiry re-arms the SAS prompt; `REPAIR` may
  otherwise only *shorten* a timer already running, and any `KEYS` clears both the timer and the
  evidence.

  Each half exists to stop the other going too far. Without the local check, one spoofed plaintext
  datagram could raise a pairing prompt out of nothing. Without the `REPAIR` evidence, the prompt
  would appear whenever the phone was merely *absent* for a few seconds — a restart or a Wi-Fi blip
  — because a phone that still knows the desktop answers `KEYS`, never `REPAIR`. And without
  either, a phone that genuinely forgot the desktop leaves it sending HELOs forever with no way back.

## Auto-discovery
Same UDP port. The desktop broadcasts `MICRO?` to `255.255.255.255:50005` and every interface's
directed broadcast every 5 s (also while connected, so an IP change is noticed). The phone (service
running) answers by unicast `MICRO!<port>|<deviceName>|<id>`, at most ~10 replies/s in total
(amplification cap). `<id>` is an **opaque per-install token**, not the identity key — discovery
answers any prober, so the crypto identity is never leaked there; the desktop uses it only to collapse
multiple IPs of one phone (Wi-Fi + USB tether) into one entry and to follow the phone across IPs
(only once the old address has stopped answering discovery, so a dual-homed phone is not "followed"
back and forth). While no client is live the phone holds a Wi-Fi multicast lock so these broadcasts
are delivered with the screen off; it is released while streaming (battery).

The desktop saves the last phone's identity key only after authenticating `KEYS`. An automatic
connection must match that key even if a different trusted phone now uses the same IP address.
An IP-only preference from an older client requires one manual selection. An initial connection
can follow the same discovery ID after 15 s if the original address has gone silent. Recent
pairing activity defers the move for 20 s. A move before the first verified session requires
a fresh SAS when there is no saved key. A live session always stays on its current address.

## What stays plaintext
Discovery (`MICRO?`/`MICRO!`), the pairing bootstrap (`PC`/`PS`/`PR`/`PK`, `PA`, `AUTH:*`), and the
`REPAIR`/`BUSY` hints. Everything else — `HELO` (authenticated), `KEYS` (authenticated), `CT`
(sealed), audio (sealed) — is protected. None of the plaintext messages can move, mute, re-key or
end a live session.
