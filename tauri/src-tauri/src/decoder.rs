//! Decode on a worker thread. A full playback buffer can block the consumer of each block,
//! so memory usage stays independent of the duration of the selected file.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rubato::{Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CodecParameters, CODEC_TYPE_OPUS};
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, Packet, SeekMode, SeekTo, Track};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{Limit, MetadataOptions};
use symphonia::core::probe::Hint;
use symphonia::core::units::TimeBase;
use symphonia::default::{get_codecs, get_probe};

const RATE: u32 = 48_000;
const BLOCK: usize = 1024;
type DecodeResult<T> = Result<T, Box<dyn std::error::Error>>;

// Warm up predictive codecs, lapped frames and the resampler before releasing any sound.
const PREROLL_MS: u64 = 200;

// Some demuxers scan frame headers on an accurate seek. A newer seek/track must also
// interrupt that scan, long before the decoder would normally emit its first sample.
struct CancellableFile {
    file: File,
    cancelled: Arc<AtomicBool>,
}

impl Read for CancellableFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        self.file.read(buf)
    }
}

impl Seek for CancellableFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

impl MediaSource for CancellableFile {
    fn is_seekable(&self) -> bool {
        self.file.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.file.byte_len()
    }
}

fn probe(stream: MediaSourceStream, path: &Path) -> DecodeResult<Box<dyn FormatReader>> {
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|ext| ext.to_str()) {
        hint.with_extension(ext);
    }
    let options = FormatOptions { enable_gapless: true, ..Default::default() };
    let metadata = MetadataOptions {
        limit_metadata_bytes: Limit::Maximum(65536),
        limit_visual_bytes: Limit::Maximum(0),
    };
    Ok(get_probe().format(&hint, stream, &options, &metadata)?.format)
}

fn audio_track(reader: &dyn FormatReader) -> DecodeResult<&Track> {
    reader
        .tracks()
        .iter()
        .find(|t| {
            t.codec_params.codec == CODEC_TYPE_OPUS || get_codecs().get_codec(t.codec_params.codec).is_some()
        })
        .ok_or_else(|| "No supported audio track".into())
}

// Convert container ticks, not bytes or decoder packets, to the player's 48 kHz clock.
fn output_frames(base: TimeBase, ticks: u64) -> Option<u64> {
    let (numer, denom) = (base.numer, base.denom);
    if numer == 0 || denom == 0 {
        return None;
    }
    let scaled = u128::from(ticks) * u128::from(numer) * u128::from(RATE);
    u64::try_from(scaled / u128::from(denom)).ok()
}

fn track_duration_ms(params: &CodecParameters) -> Option<u64> {
    let base = params.time_base.or_else(|| params.sample_rate.map(|denom| TimeBase { numer: 1, denom }))?;
    let mut frames = output_frames(base, params.n_frames?)?;
    if params.codec == CODEC_TYPE_OPUS {
        // Ogg granule positions include the pre-skip specified by the Opus header.
        let header = params.extra_data.as_deref()?.get(10..12)?;
        frames = frames.saturating_sub(u64::from(u16::from_le_bytes([header[0], header[1]])));
    }
    (frames > 0).then(|| frames.div_ceil(u64::from(RATE / 1000)))
}

/// Read container metadata only. For unindexed streams the final length is known at EOF.
pub(crate) fn duration_ms(path: &Path) -> Option<u64> {
    let stream = MediaSourceStream::new(Box::new(File::open(path).ok()?), Default::default());
    let reader = probe(stream, path).ok()?;
    track_duration_ms(&audio_track(&*reader).ok()?.codec_params)
}

fn seek_with_preroll(reader: &mut dyn FormatReader, position_ms: u64) -> DecodeResult<()> {
    let track = audio_track(reader)?;
    let params = &track.codec_params;
    let base = params.time_base.ok_or("Missing time base")?;
    if base.numer == 0 || base.denom == 0 {
        return Err("Invalid time base".into());
    }
    let ticks =
        (u128::from(position_ms - PREROLL_MS) * u128::from(base.denom)) / (1000 * u128::from(base.numer));
    let ts = params.start_ts.checked_add(u64::try_from(ticks)?).ok_or("Seek overflow")?;
    let track_id = track.id;
    let result = reader.seek(SeekMode::Accurate, SeekTo::TimeStamp { track_id, ts })?;
    if result.track_id != track_id || result.actual_ts > ts {
        return Err("Inaccurate seek".into());
    }
    Ok(())
}

pub(crate) fn decode(
    path: &Path,
    position_ms: u64,
    cancelled: Arc<AtomicBool>,
    ready: impl FnOnce(u64, u64),
    mut emit: impl FnMut(&[f32]) -> bool,
) -> DecodeResult<()> {
    let open = || {
        let source = CancellableFile { file: File::open(path)?, cancelled: cancelled.clone() };
        probe(MediaSourceStream::new(Box::new(source), Default::default()), path)
    };
    let mut reader = open()?;
    let duration = track_duration_ms(&audio_track(&*reader)?.codec_params);
    let position_ms = duration.map_or(position_ms, |ms| position_ms.min(ms - 1));
    ready(position_ms, duration.unwrap_or(0));
    if position_ms > PREROLL_MS {
        let mut delivered = false;
        let result = seek_with_preroll(&mut *reader, position_ms).and_then(|()| {
            decode_stream(reader, position_ms, true, |samples| {
                delivered = true;
                emit(samples)
            })
        });
        if delivered || cancelled.load(Ordering::Acquire) {
            return result;
        }
        // Unsupported or broken index. Never retry after audio has reached the ring buffer.
        reader = open()?;
    }
    decode_stream(reader, position_ms, false, emit)
}

fn next_packet(reader: &mut dyn FormatReader, id: u32) -> DecodeResult<Option<Packet>> {
    loop {
        match reader.next_packet() {
            Ok(packet) if packet.track_id() == id => return Ok(Some(packet)),
            Ok(_) => continue,
            Err(Error::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
}

fn decode_stream(
    mut reader: Box<dyn FormatReader>,
    position_ms: u64,
    seeked: bool,
    mut emit: impl FnMut(&[f32]) -> bool,
) -> DecodeResult<()> {
    let track = audio_track(&*reader)?;
    let id = track.id;
    let params = &track.codec_params;
    let target = position_ms.checked_mul(u64::from(RATE / 1000)).ok_or("Seek overflow")?;
    let mut skip = target;
    if params.codec == CODEC_TYPE_OPUS {
        // Symphonia demuxes Ogg Opus. The same libopus used for the phone decodes it to mono.
        let header = params.extra_data.as_deref().ok_or("Missing Opus header")?;
        if header.len() < 19 || header[18] != 0 {
            return Err("Unsupported Opus channel mapping".into());
        }
        skip = skip.saturating_add(u64::from(u16::from_le_bytes([header[10], header[11]])));
        let start_ts = params.start_ts;
        let gain = i16::from_le_bytes([header[16], header[17]]);
        let mut decoder = opus::Decoder::new(48000, opus::Channels::Mono)?;
        decoder.set_gain(i32::from(gain))?;
        let mut samples = [0.0; 5760]; // 120 ms, the longest Opus packet.
        let mut emitted = false;
        let mut first = true;
        while let Some(packet) = next_packet(&mut *reader, id)? {
            if first && seeked {
                skip = skip.saturating_sub(packet.ts.saturating_sub(start_ts));
            }
            first = false;
            if packet.buf().is_empty() {
                return Err("Empty Opus packet".into());
            }
            let count = decoder.decode_float(packet.buf(), &mut samples[..], false)?;
            let start = skip.min(count as u64) as usize;
            skip -= start as u64;
            let end = count.saturating_sub(packet.trim_end as usize).max(start);
            for block in samples[start..end].chunks(BLOCK) {
                emitted = true;
                if !emit(block) {
                    return Ok(());
                }
            }
        }
        return if emitted { Ok(()) } else { Err("Empty Opus track".into()) };
    }

    let mut decoder = get_codecs().make(params, &Default::default())?;
    let mut scratch: Option<SampleBuffer<f32>> = None;
    let mut output = None;
    let (start_ts, time_base) = (params.start_ts, params.time_base);
    while let Some(packet) = next_packet(&mut *reader, id)? {
        let decoded = decoder.decode(&packet)?;
        if decoded.frames() == 0 {
            continue;
        }
        let spec = *decoded.spec();
        let channels = spec.channels.count();
        if channels == 0 || !(1000..=768000).contains(&spec.rate) {
            return Err("Invalid channel count or sample rate".into());
        }
        let mono = match &mut output {
            Some(output) => output,
            None => {
                // Lapped codecs may consume a warm-up packet before producing frames.
                // Align to the first actual PCM timestamp, then trim after resampling.
                if seeked {
                    let elapsed = packet.ts.saturating_sub(start_ts);
                    let frames = time_base
                        .and_then(|base| output_frames(base, elapsed))
                        .ok_or("Invalid packet time")?;
                    skip = target.checked_sub(frames).ok_or("Seek overshot target")?;
                }
                output.insert(MonoOutput::new(spec.rate, skip)?)
            }
        };
        if spec.rate != mono.rate {
            return Err("Sample rate changed within track".into());
        }
        let buffer = scratch.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
        if buffer.capacity() < decoded.frames() * channels {
            *buffer = SampleBuffer::new(decoded.capacity() as u64, spec);
        }
        buffer.copy_interleaved_ref(decoded);
        for frame in buffer.samples().chunks_exact(channels) {
            let value = frame.iter().sum::<f32>() / channels as f32;
            mono.input.push(if value.is_finite() { value } else { 0.0 });
            if mono.input.len() == BLOCK && !mono.write(&mut emit)? {
                return Ok(());
            }
        }
    }
    let mut mono = output.ok_or("Empty audio track")?;
    // Include the last partial block and flush delayed samples even for an exact block multiple.
    while !mono.input.is_empty() || mono.written < mono.expected() {
        if !mono.write(&mut emit)? {
            break;
        }
    }
    Ok(())
}

struct MonoOutput {
    rate: u32,
    input: Vec<f32>,
    filter: Option<SincFixedIn<f32>>,
    output: Vec<Vec<f32>>,
    received: u64,
    written: u64,
    skip: u64,
}

impl MonoOutput {
    fn new(rate: u32, skip: u64) -> DecodeResult<Self> {
        let filter = if rate == RATE {
            None
        } else {
            let parameters = SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: 0.95,
                interpolation: SincInterpolationType::Linear,
                oversampling_factor: 128,
                window: WindowFunction::Blackman2,
            };
            Some(SincFixedIn::new(RATE as f64 / rate as f64, 1.0, parameters, BLOCK, 1)?)
        };
        Ok(Self {
            rate,
            input: Vec::with_capacity(BLOCK),
            output: filter.as_ref().map(|r| r.output_buffer_allocate(true)).unwrap_or_default(),
            filter,
            received: 0,
            written: 0,
            skip,
        })
    }

    fn expected(&self) -> u64 {
        (self.received * u64::from(RATE)).div_ceil(u64::from(self.rate))
    }

    fn write(&mut self, emit: &mut impl FnMut(&[f32]) -> bool) -> DecodeResult<bool> {
        self.received += self.input.len() as u64;
        let remaining = self.expected() - self.written;
        let samples = if let Some(filter) = &mut self.filter {
            self.input.resize(BLOCK, 0.0);
            let (_, count) = filter.process_into_buffer(&[&self.input], &mut self.output, None)?;
            // SincFixedIn returns a shorter first block to account for its lookahead.
            &self.output[0][..count]
        } else {
            &self.input[..]
        };
        let count = remaining.min(samples.len() as u64) as usize;
        let discard = self.skip.min(count as u64) as usize;
        self.skip -= discard as u64;
        let keep_going = samples[discard..count].chunks(BLOCK).all(emit);
        self.written += count as u64;
        self.input.clear();
        Ok(keep_going)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn stereo_wav(rate: u32, frames: usize) -> MediaSourceStream {
        wav(rate, frames, |_| 16384)
    }

    fn wav(rate: u32, frames: usize, left: impl Fn(usize) -> i16) -> MediaSourceStream {
        let bytes = frames as u32 * 4;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * 4).to_le_bytes());
        wav.extend(b"\x04\0\x10\0data");
        wav.extend(bytes.to_le_bytes());
        for index in 0..frames {
            wav.extend(left(index).to_le_bytes());
            wav.extend(0_i16.to_le_bytes());
        }
        MediaSourceStream::new(Box::new(Cursor::new(wav)), Default::default())
    }

    #[test]
    fn seek_and_linear_fallback_agree_at_the_actual_sample() {
        let target_ms = 827;
        let target_frame = target_ms as usize * 48;
        for seeked in [false, true] {
            let stream = wav(RATE, 48_000, |i| if i == target_frame { 16_384 } else { -8192 });
            let mut reader = probe(stream, Path::new("marker.wav")).unwrap();
            if seeked {
                seek_with_preroll(&mut *reader, target_ms).unwrap();
            }
            let mut samples = Vec::new();
            decode_stream(reader, target_ms, seeked, |block| {
                samples.extend_from_slice(block);
                true
            })
            .unwrap();
            assert_eq!(samples.len(), 48_000 - target_frame);
            assert_eq!(samples[0], 0.25);
            assert!(samples[1..].iter().all(|&sample| sample == -0.125));
        }
    }

    #[test]
    fn duration_seek_and_pause_share_the_48khz_playback_clock() {
        let path = std::env::temp_dir().join(format!("micro-{}.wav", uuid::Uuid::new_v4()));
        std::io::copy(&mut stereo_wav(44_100, 44_100 * 3), &mut File::create_new(&path).unwrap()).unwrap();
        assert_eq!(duration_ms(&path), Some(3000));
        let player = crate::player::Playback::new();
        player.play(9, 1, path.clone()).unwrap();
        player.seek(9, 1, 2, 2000, path.clone(), true).unwrap();
        assert!(player.seek(9, 1, 3, 0, path.clone(), false).is_err());
        assert!(player.set_paused(9, 1, false).is_err());
        assert!(player.set_paused(11, 2, false).is_err());
        player.seek(9, 2, 3, 500, path.clone(), true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while player.progress().unwrap().duration_ms == 0 {
            assert!(std::time::Instant::now() < deadline, "missing duration while paused");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let paused = player.progress().unwrap();
        assert_eq!((paused.position_ms, paused.duration_ms), (500, 3000));
        let mut out = [0.0; 480];
        player.render(|track| track.unwrap().mix(&mut out, 1, RATE, true, 1.0));
        assert_eq!(out, [0.0; 480]);
        assert_eq!(player.progress().unwrap(), paused);
        player.set_paused(9, 3, false).unwrap();
        while player.progress().unwrap().position_ms == 500 {
            assert!(std::time::Instant::now() < deadline, "decoder did not resume");
            player.render(|track| track.unwrap().mix(&mut out, 1, RATE, true, 1.0));
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(player.progress().unwrap().position_ms, 510);
        player.stop();
        assert!(player.progress().is_none());
        assert!(player.seek(9, 3, 4, 0, path.clone(), false).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn stereo_and_resampling_preserve_short_clips_and_the_last_block() {
        for (rate, frames) in [(RATE, 1), (44_100, 220), (96_000, BLOCK), (44_100, BLOCK * 3 + 5)] {
            let mut mono = Vec::new();
            decode_stream(
                probe(stereo_wav(rate, frames), Path::new("test.wav")).unwrap(),
                0,
                false,
                |block| {
                    assert!(!block.is_empty() && block.len() <= BLOCK);
                    mono.extend_from_slice(block);
                    true
                },
            )
            .unwrap();
            assert_eq!(mono.len(), (frames * RATE as usize).div_ceil(rate as usize));
            let average = mono.iter().sum::<f32>() / mono.len() as f32;
            assert!((average - 0.25).abs() < 0.005, "{rate} Hz, {frames} frames: {average}");
        }
    }

    #[test]
    fn cancellation_stops_even_mid_packet_and_empty_audio_is_rejected() {
        let mut calls = 0;
        decode_stream(probe(stereo_wav(8_000, BLOCK * 3), Path::new("test.wav")).unwrap(), 0, false, |_| {
            calls += 1;
            false
        })
        .unwrap();
        assert_eq!(calls, 1);
        assert!(probe(stereo_wav(RATE, 0), Path::new("test.wav"))
            .and_then(|reader| decode_stream(reader, 0, false, |_| panic!()))
            .is_err());
    }

    #[test]
    fn file_worker_streams_past_the_buffer_and_reports_missing_files() {
        let player = crate::player::Playback::new();
        let path = std::env::temp_dir().join(format!("micro-{}.wav", uuid::Uuid::new_v4()));
        let frames = RATE as usize * 3 + 17;
        std::io::copy(&mut stereo_wav(RATE, frames), &mut File::create_new(&path).unwrap()).unwrap();

        for generation in 1..=2 {
            player.play(9, generation, path.clone()).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut heard = 0;
            let mut events = Vec::<String>::new();
            while events.last().map(String::as_str) != Some("clip-ended") {
                assert!(std::time::Instant::now() < deadline, "decoder stalled");
                let mut out = [0.0; 1024];
                player.render(|track| track.unwrap().mix(&mut out, 1, RATE, true, 1.0));
                heard += out.iter().filter(|&&sample| sample == 0.25).count();
                player.poll(false, |name, event| {
                    assert_eq!((event.id, event.generation), (9, generation));
                    assert_eq!(event.failed, generation == 2);
                    assert_eq!(event.missing, generation == 2);
                    events.push(name.to_owned());
                });
                if out[0] == 0.0 {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            if generation == 1 {
                assert_eq!(events, ["clip-started", "clip-ended"]);
                assert_eq!(heard, frames);
                std::fs::remove_file(&path).unwrap();
            } else {
                assert_eq!(events, ["clip-ended"]);
                assert_eq!(heard, 0);
            }
        }
    }
}
