//! In-app audio player backed by Symphonia (MP3, AAC/M4A, Ogg/Vorbis, WAV, FLAC,
//! MP4 audio tracks) and `PulseSink` (PipeWire/PulseAudio).

use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase};

use super::pulse::PulseSink;

/// Maximum frames written to PulseAudio per chunk (~21 ms at 48 kHz), keeping
/// pause, seek, volume, and mute responsive without overhead.
const WRITE_CHUNK_FRAMES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayState {
    Playing,
    Paused,
    Ended,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct AudioSnapshot {
    pub state: PlayState,
    pub position_secs: f64,
    pub duration_secs: Option<f64>,
    pub volume: f32,
    pub muted: bool,
}

/// Interpolated audio playback clock shared with `VideoPlayer` for A/V sync.
#[derive(Default)]
pub struct AudioClock {
    inner: Mutex<ClockInner>,
}

#[derive(Default)]
struct ClockInner {
    active: bool,
    base_secs: f64,
    updated_at: Option<Instant>,
}

impl AudioClock {
    pub fn set_playing(&self, secs: f64) {
        if let Ok(mut g) = self.inner.lock() {
            g.active = true;
            g.base_secs = secs.max(0.0);
            g.updated_at = Some(Instant::now());
        }
    }

    pub fn set_inactive(&self, secs: f64) {
        if let Ok(mut g) = self.inner.lock() {
            g.active = false;
            g.base_secs = secs.max(0.0);
            g.updated_at = None;
        }
    }

    /// Current playback time in seconds when audio is actively playing.
    pub fn position_secs(&self) -> Option<f64> {
        let g = self.inner.lock().ok()?;
        if !g.active {
            return None;
        }
        let elapsed = g.updated_at.map_or(0.0, |t| t.elapsed().as_secs_f64());
        // Clamp extrapolation so a stalled write never runs away.
        Some(g.base_secs + elapsed.min(0.25))
    }
}

struct Shared {
    desired_playing: bool,
    pending_seek: Option<f64>,
    volume: f32,
    muted: bool,
    stop: bool,
    snapshot: AudioSnapshot,
}

pub struct AudioPlayer {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    clock: Arc<AudioClock>,
    worker: Option<JoinHandle<()>>,
}

struct OpenedAudio {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    start_secs: f64,
    duration_secs: Option<f64>,
}

impl AudioPlayer {
    /// Open an audio file (MP3, M4A/AAC, Ogg, WAV, FLAC, etc.) for standalone playback.
    pub fn open(path: &Path, auto_play: bool, volume: f32, muted: bool) -> Result<Self> {
        let opened = open_audio_track(path)?;
        Ok(Self::spawn(opened, "Audio", auto_play, volume, muted))
    }

    /// Open the audio track of an MP4/MOV video file, returning `Ok(None)` if the file
    /// has no audio track or an unsupported audio codec so silent video still plays.
    pub fn open_for_video(path: &Path, auto_play: bool, volume: f32, muted: bool) -> Option<Self> {
        match open_audio_track(path) {
            Ok(opened) => Some(Self::spawn(opened, "Video Audio", auto_play, volume, muted)),
            Err(e) => {
                tracing::debug!(path = %path.display(), "video audio track unavailable: {e:#}");
                None
            }
        }
    }

    fn spawn(opened: OpenedAudio, stream_name: &'static str, auto_play: bool, volume: f32, muted: bool) -> Self {
        let volume = volume.clamp(0.0, 1.0);
        let initial_state = if auto_play { PlayState::Playing } else { PlayState::Paused };
        let shared = Arc::new((
            Mutex::new(Shared {
                desired_playing: auto_play,
                pending_seek: None,
                volume,
                muted,
                stop: false,
                snapshot: AudioSnapshot {
                    state: initial_state,
                    position_secs: 0.0,
                    duration_secs: opened.duration_secs,
                    volume,
                    muted,
                },
            }),
            Condvar::new(),
        ));
        let clock = Arc::new(AudioClock::default());
        let shared_w = Arc::clone(&shared);
        let clock_w = Arc::clone(&clock);
        let worker = std::thread::Builder::new()
            .name("sola-signal-audio".into())
            .spawn(move || worker_loop(opened, stream_name, shared_w, clock_w))
            .ok();
        Self { shared, clock, worker }
    }

    pub fn clock(&self) -> Arc<AudioClock> {
        Arc::clone(&self.clock)
    }

    pub fn snapshot(&self) -> AudioSnapshot {
        self.shared.0.lock().expect("audio lock").snapshot.clone()
    }

    pub fn play(&self) {
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().expect("audio lock");
        if matches!(g.snapshot.state, PlayState::Error(_)) {
            return;
        }
        if g.snapshot.state == PlayState::Ended {
            g.pending_seek = Some(0.0);
        }
        g.desired_playing = true;
        g.snapshot.state = PlayState::Playing;
        cv.notify_all();
    }

    pub fn pause(&self) {
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().expect("audio lock");
        g.desired_playing = false;
        if g.snapshot.state == PlayState::Playing {
            g.snapshot.state = PlayState::Paused;
        }
        self.clock.set_inactive(g.snapshot.position_secs);
        cv.notify_all();
    }

    pub fn toggle(&self) {
        let playing = self.shared.0.lock().expect("audio lock").snapshot.state == PlayState::Playing;
        if playing { self.pause() } else { self.play() }
    }

    pub fn seek(&self, secs: f64) {
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().expect("audio lock");
        if matches!(g.snapshot.state, PlayState::Error(_)) {
            return;
        }
        let clamped = match g.snapshot.duration_secs {
            Some(dur) => secs.clamp(0.0, dur),
            None => secs.max(0.0),
        };
        g.pending_seek = Some(clamped);
        g.snapshot.position_secs = clamped;
        if g.snapshot.state == PlayState::Ended {
            g.snapshot.state = if g.desired_playing { PlayState::Playing } else { PlayState::Paused };
        }
        self.clock.set_inactive(clamped);
        cv.notify_all();
    }

    pub fn set_volume(&self, volume: f32) {
        let (lock, _) = &*self.shared;
        let mut g = lock.lock().expect("audio lock");
        let v = volume.clamp(0.0, 1.0);
        g.volume = v;
        g.snapshot.volume = v;
    }

    pub fn set_muted(&self, muted: bool) {
        let (lock, _) = &*self.shared;
        let mut g = lock.lock().expect("audio lock");
        g.muted = muted;
        g.snapshot.muted = muted;
    }

    pub fn stop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            let mut g = lock.lock().expect("audio lock");
            g.stop = true;
            g.desired_playing = false;
            cv.notify_all();
        }
        self.clock.set_inactive(0.0);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn open_audio_track(path: &Path) -> Result<OpenedAudio> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| anyhow!("Unsupported or unreadable audio format: {e}"))?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow!("No audio track found in file."))?;
    let track_id = track.id;
    let time_base = track.time_base;
    let start_secs = time_base
        .and_then(|tb| tb.calc_time(track.start_ts))
        .map_or(0.0, |t| t.as_secs_f64());

    let duration_secs = track
        .duration
        .and_then(|dur| time_base?.calc_duration(dur))
        .or_else(|| {
            let info = format.media_info();
            info.duration.and_then(|dur| info.time_base?.calc_duration(dur))
        })
        .map(|t| t.as_secs_f64())
        .filter(|d| d.is_finite() && *d > 0.0);

    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| anyhow!("Missing audio codec parameters."))?;

    let decoder = symphonia::default::get_codecs()
        .make_audio_decoder(audio_params, &AudioDecoderOptions::default())
        .map_err(|e| anyhow!("Unsupported audio codec: {e}"))?;

    Ok(OpenedAudio { format, decoder, track_id, time_base, start_secs, duration_secs })
}

fn worker_loop(
    mut opened: OpenedAudio,
    stream_name: &'static str,
    shared: Arc<(Mutex<Shared>, Condvar)>,
    clock: Arc<AudioClock>,
) {
    let (lock, cv) = &*shared;
    let mut sink: Option<PulseSink> = None;
    let mut interleaved = Vec::<f32>::new();
    let mut out_buf = Vec::<f32>::new();
    let mut anchor_secs = 0.0f64;
    let mut frames_since_anchor = 0u64;
    let mut current_rate = 0u32;
    let mut ended = false;
    let mut need_flush_on_pause = false;

    loop {
        // Wait while paused/ended unless stopped or a seek arrives.
        let (seek_req, should_play) = {
            let mut g = lock.lock().expect("audio lock");
            loop {
                if g.stop {
                    return;
                }
                if let Some(target) = g.pending_seek.take() {
                    break (Some(target), g.desired_playing);
                }
                if g.desired_playing && !ended {
                    break (None, true);
                }
                if need_flush_on_pause {
                    need_flush_on_pause = false;
                    drop(g);
                    if let Some(s) = sink.as_mut() {
                        s.flush();
                    }
                    g = lock.lock().expect("audio lock");
                    continue;
                }
                g = cv.wait(g).expect("audio wait");
            }
        };

        if let Some(target_secs) = seek_req {
            if let Some(s) = sink.as_mut() {
                s.flush();
            }
            let seek_time = Time::try_from_secs_f64((target_secs + opened.start_secs).max(0.0)).unwrap_or(Time::ZERO);
            match opened.format.seek(SeekMode::Coarse, SeekTo::Time { time: seek_time, track_id: Some(opened.track_id) }) {
                Ok(seeked) => {
                    opened.decoder.reset();
                    ended = false;
                    let actual = opened
                        .time_base
                        .and_then(|tb| tb.calc_time(seeked.actual_ts))
                        .map_or(target_secs, |t| (t.as_secs_f64() - opened.start_secs).max(0.0));
                    anchor_secs = actual;
                    frames_since_anchor = 0;
                    let mut g = lock.lock().expect("audio lock");
                    g.snapshot.position_secs = actual;
                    g.snapshot.state = if g.desired_playing { PlayState::Playing } else { PlayState::Paused };
                    if !g.desired_playing {
                        clock.set_inactive(actual);
                    }
                }
                Err(e) => {
                    tracing::debug!("audio seek to {target_secs:.2}s failed: {e}");
                }
            }
            if !should_play {
                continue;
            }
        }

        // Pull next packet belonging to our audio track.
        let packet = match opened.format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => {
                if let Some(s) = sink.as_mut() {
                    s.drain();
                }
                ended = true;
                let mut g = lock.lock().expect("audio lock");
                if let Some(dur) = g.snapshot.duration_secs {
                    g.snapshot.position_secs = dur;
                } else {
                    g.snapshot.duration_secs = Some(g.snapshot.position_secs);
                }
                g.desired_playing = false;
                g.snapshot.state = PlayState::Ended;
                clock.set_inactive(g.snapshot.position_secs);
                continue;
            }
            Err(SymError::IoError(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                if let Some(s) = sink.as_mut() {
                    s.drain();
                }
                ended = true;
                let mut g = lock.lock().expect("audio lock");
                g.desired_playing = false;
                g.snapshot.state = PlayState::Ended;
                clock.set_inactive(g.snapshot.position_secs);
                continue;
            }
            Err(e) => {
                let mut g = lock.lock().expect("audio lock");
                g.desired_playing = false;
                g.snapshot.state = PlayState::Error(format!("Audio playback error: {e}"));
                clock.set_inactive(g.snapshot.position_secs);
                return;
            }
        };

        if packet.track_id != opened.track_id {
            continue;
        }

        let decoded = match opened.decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymError::DecodeError(why)) => {
                tracing::debug!("skipping corrupt audio frame: {why}");
                continue;
            }
            Err(SymError::ResetRequired) => {
                opened.decoder.reset();
                continue;
            }
            Err(e) => {
                let mut g = lock.lock().expect("audio lock");
                g.desired_playing = false;
                g.snapshot.state = PlayState::Error(format!("Audio decode error: {e}"));
                clock.set_inactive(g.snapshot.position_secs);
                return;
            }
        };

        let frames = decoded.frames();
        if frames == 0 {
            continue;
        }
        let spec = decoded.spec();
        let rate = spec.rate();
        let src_channels = decoded.num_planes();
        if rate == 0 || src_channels == 0 {
            continue;
        }
        let dst_channels: u8 = if src_channels == 1 { 1 } else { 2 };

        // Sync anchor to packet PTS when starting or after format change.
        if frames_since_anchor == 0
            && let Some(tb) = opened.time_base
            && let Some(time) = tb.calc_time(packet.pts)
        {
            anchor_secs = (time.as_secs_f64() - opened.start_secs).max(0.0);
        }

        // Open or reopen PulseSink if sample format changed.
        let need_sink = sink.as_ref().is_none_or(|s| s.rate() != rate || s.channels() != dst_channels);
        if need_sink {
            drop(sink.take());
            match PulseSink::open(stream_name, rate, dst_channels) {
                Ok(new_sink) => {
                    sink = Some(new_sink);
                    current_rate = rate;
                }
                Err(e) => {
                    let mut g = lock.lock().expect("audio lock");
                    g.desired_playing = false;
                    g.snapshot.state = PlayState::Error(e.to_string());
                    clock.set_inactive(g.snapshot.position_secs);
                    return;
                }
            }
        }

        let total_samples = decoded.samples_interleaved();
        interleaved.resize(total_samples, 0.0);
        decoded.copy_to_slice_interleaved(&mut interleaved[..total_samples]);

        // Downmix >2 channels to stereo if needed.
        downmix_to_output(&interleaved, src_channels, frames, &mut out_buf);

        let dst_ch = dst_channels as usize;
        let chunk_samples = WRITE_CHUNK_FRAMES * dst_ch;
        let mut offset = 0;

        while offset < out_buf.len() {
            let (stop, playing, has_seek, gain) = {
                let g = lock.lock().expect("audio lock");
                let gain = if g.muted { 0.0 } else { g.volume.powf(1.5) };
                (g.stop, g.desired_playing, g.pending_seek.is_some(), gain)
            };
            if stop {
                return;
            }
            if !playing || has_seek {
                need_flush_on_pause = true;
                break;
            }

            let end = (offset + chunk_samples).min(out_buf.len());
            let slice = &mut out_buf[offset..end];
            if (gain - 1.0).abs() > f32::EPSILON {
                for s in slice.iter_mut() {
                    *s = (*s * gain).clamp(-1.0, 1.0);
                }
            }

            let Some(s) = sink.as_mut() else { break };
            if let Err(e) = s.write_f32(slice) {
                let mut g = lock.lock().expect("audio lock");
                g.desired_playing = false;
                g.snapshot.state = PlayState::Error(e.to_string());
                clock.set_inactive(g.snapshot.position_secs);
                return;
            }

            let written_frames = ((end - offset) / dst_ch) as u64;
            frames_since_anchor += written_frames;
            let latency_secs = s.latency_us() as f64 / 1_000_000.0;
            let played_secs = (anchor_secs + frames_since_anchor as f64 / current_rate.max(1) as f64 - latency_secs).max(0.0);

            {
                let mut g = lock.lock().expect("audio lock");
                g.snapshot.position_secs = played_secs;
                if g.desired_playing && g.pending_seek.is_none() {
                    clock.set_playing(played_secs);
                }
            }
            need_flush_on_pause = true;
            offset = end;
        }
    }
}

/// Convert `src` interleaved samples with `src_channels` into `dst` (mono if 1 ch, else stereo).
fn downmix_to_output(src: &[f32], src_channels: usize, frames: usize, dst: &mut Vec<f32>) {
    if src_channels <= 2 {
        dst.clear();
        dst.extend_from_slice(&src[..frames * src_channels]);
        return;
    }
    dst.clear();
    dst.reserve(frames * 2);
    if src_channels == 6 {
        // Standard 5.1 layout: FL, FR, FC, LFE, BL, BR
        const SQRT1_2: f32 = std::f32::consts::FRAC_1_SQRT_2;
        for f in 0..frames {
            let base = f * 6;
            let fl = src[base];
            let fr = src[base + 1];
            let fc = src[base + 2];
            let bl = src[base + 4];
            let br = src[base + 5];
            dst.push(((fl + fc * SQRT1_2 + bl * SQRT1_2) * 0.7).clamp(-1.0, 1.0));
            dst.push(((fr + fc * SQRT1_2 + br * SQRT1_2) * 0.7).clamp(-1.0, 1.0));
        }
    } else {
        let scale = 1.0 / (src_channels as f32 * 0.5).max(1.0);
        for f in 0..frames {
            let base = f * src_channels;
            let mut l = 0.0f32;
            let mut r = 0.0f32;
            for ch in 0..src_channels {
                if ch % 2 == 0 { l += src[base + ch]; } else { r += src[base + ch]; }
            }
            dst.push((l * scale).clamp(-1.0, 1.0));
            dst.push((r * scale).clamp(-1.0, 1.0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Build a minimal valid 16-bit PCM WAV file in memory (440 Hz tone).
    fn make_test_wav(sample_rate: u32, channels: u16, frames: usize) -> Vec<u8> {
        let bits_per_sample = 16u16;
        let block_align = channels * (bits_per_sample / 8);
        let byte_rate = sample_rate * block_align as u32;
        let data_bytes = (frames * block_align as usize) as u32;
        let riff_size = 36 + data_bytes;

        let mut buf = Vec::with_capacity((44 + data_bytes) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM format
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits_per_sample.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let t = i as f32 / sample_rate as f32;
            let sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 16000.0) as i16;
            for _ in 0..channels {
                buf.extend_from_slice(&sample.to_le_bytes());
            }
        }
        buf
    }

    #[test]
    fn probes_and_decodes_audio_via_symphonia() {
        let dir = std::env::temp_dir().join(format!("sola-signal-audio-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("tone.wav");
        let wav = make_test_wav(48_000, 2, 24_000); // 0.5 s stereo
        std::fs::File::create(&wav_path).unwrap().write_all(&wav).unwrap();

        let mut opened = open_audio_track(&wav_path).expect("opens WAV");
        let dur = opened.duration_secs.expect("duration known");
        assert!((dur - 0.5).abs() < 0.02, "expected ~0.5s, got {dur}");

        let mut total_frames = 0usize;
        let mut peak = 0.0f32;
        while let Ok(Some(pkt)) = opened.format.next_packet() {
            if pkt.track_id != opened.track_id {
                continue;
            }
            let buf = opened.decoder.decode(&pkt).expect("decodes PCM");
            assert_eq!(buf.spec().rate(), 48_000);
            assert_eq!(buf.num_planes(), 2);
            total_frames += buf.frames();
            let mut samples = vec![0.0f32; buf.samples_interleaved()];
            buf.copy_to_slice_interleaved(&mut samples);
            for s in samples {
                peak = peak.max(s.abs());
            }
        }
        assert_eq!(total_frames, 24_000);
        assert!(peak > 0.4 && peak < 0.6, "unexpected peak {peak}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn downmixes_5_1_to_stereo() {
        let frame = [0.5f32, 0.25, 0.5, 0.1, 0.2, 0.4];
        let mut out = Vec::new();
        downmix_to_output(&frame, 6, 1, &mut out);
        assert_eq!(out.len(), 2);
        assert!(out[0] > 0.5 && out[0] <= 1.0);
        assert!(out[1] > 0.4 && out[1] <= 1.0);
    }
}
