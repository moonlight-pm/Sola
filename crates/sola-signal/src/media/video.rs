//! Pure-Rust MP4/MOV video player:
//! - Demuxes regular MP4/MOV via `containr` (exact PTS/CTTS, keyframes, `tkhd`
//!   rotation, `colr` color space), falling back to Symphonia's `isomp4` reader
//!   for fragmented MP4s (`moof`).
//! - Decodes H.264/AVC (Baseline/Main/High/High-10, CABAC/CAVLC, B-frames) via
//!   `rust_h264::decoder::OrderedDecoder`.
//! - Plays synchronized audio via `AudioPlayer` (Symphonia + PipeWire/PulseAudio)
//!   and publishes 8-bit planar YUV frames into a `FrameSlot` for zero-flicker
//!   GPU shader presentation.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use containr::{CodecConfig, ContainerColour, FourCc, Packet as ContainrPacket, TrackKind};
use rust_h264::decoder::{Frame as H264Frame, OrderedDecoder};
use rust_h264::nal::{parse_avcc, parse_avcc_config, parse_sps_info};
use symphonia::core::codecs::video::well_known::CODEC_ID_H264;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

use super::audio::{AudioClock, AudioPlayer, PlayState};

/// Lookahead queue size in decoded display-order frames.
const MAX_QUEUED_FRAMES: usize = 6;
/// Safety cap when buffering fragmented MP4 video packets in memory (128 MiB).
const MAX_FRAGMENTED_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ColorMatrix {
    Bt601 = 0,
    Bt709 = 1,
}

/// One decoded 8-bit planar YUV video frame ready for GPU texture upload.
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub chroma_width: u32,
    pub chroma_height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub color_matrix: ColorMatrix,
    pub full_range: bool,
    /// Display rotation clockwise in 90° steps: 0 = 0°, 1 = 90°, 2 = 180°, 3 = 270°.
    pub rotation: u32,
    pub seq: u64,
}

impl VideoFrame {
    pub fn display_size(&self) -> (u32, u32) {
        if self.rotation % 2 == 1 { (self.height, self.width) } else { (self.width, self.height) }
    }
}

/// Thread-safe slot holding the most recently presented video frame for the GPU shader.
#[derive(Default)]
pub struct FrameSlot {
    latest: Mutex<Option<VideoFrame>>,
    seq: AtomicU64,
    display_size: Mutex<(u32, u32)>,
}

impl FrameSlot {
    pub fn publish(&self, mut frame: VideoFrame) -> u64 {
        let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        frame.seq = seq;
        let size = frame.display_size();
        if let Ok(mut ds) = self.display_size.lock() {
            *ds = size;
        }
        if let Ok(mut guard) = self.latest.lock() {
            *guard = Some(frame);
        }
        seq
    }

    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    pub fn display_size(&self) -> (u32, u32) {
        self.display_size.lock().map_or((0, 0), |g| *g)
    }

    pub fn with_latest<R>(&self, f: impl FnOnce(&VideoFrame) -> R) -> Option<R> {
        let guard = self.latest.lock().ok()?;
        guard.as_ref().map(f)
    }
}

#[derive(Debug, Clone)]
pub struct VideoSnapshot {
    pub state: PlayState,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub dimensions: (u32, u32),
    pub has_audio: bool,
    pub volume: f32,
    pub muted: bool,
    pub frame_seq: u64,
}

struct Shared {
    desired_playing: bool,
    pending_seek: Option<f64>,
    stop: bool,
    snapshot: VideoSnapshot,
}

pub struct VideoPlayer {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    frames: Arc<FrameSlot>,
    audio: Option<AudioPlayer>,
    worker: Option<JoinHandle<()>>,
}

struct VideoMeta {
    avcc: Vec<u8>,
    length_size: usize,
    reorder_depth: usize,
    color_matrix: ColorMatrix,
    full_range: bool,
    rotation: u32,
    display_dimensions: (u32, u32),
    duration_secs: f64,
}

struct FragmentPacket {
    pts_us: i64,
    sync: bool,
    data: Box<[u8]>,
}

enum VideoDemux {
    Containr {
        demuxer: containr::mp4::Demuxer<BufReader<File>>,
        packets: Vec<ContainrPacket>,
        timebase_num: u64,
        timebase_den: u64,
        min_pts: i64,
        buf: Vec<u8>,
    },
    Fragmented {
        packets: Vec<FragmentPacket>,
    },
}

impl VideoDemux {
    fn len(&self) -> usize {
        match self {
            VideoDemux::Containr { packets, .. } => packets.len(),
            VideoDemux::Fragmented { packets } => packets.len(),
        }
    }

    fn packet_pts_us(&self, index: usize) -> i64 {
        match self {
            VideoDemux::Containr { packets, timebase_num, timebase_den, min_pts, .. } => {
                let rel = packets[index].pts.saturating_sub(*min_pts) as i128;
                ((rel * (*timebase_num as i128) * 1_000_000) / (*timebase_den as i128).max(1)) as i64
            }
            VideoDemux::Fragmented { packets } => packets[index].pts_us,
        }
    }

    fn is_sync(&self, index: usize) -> bool {
        match self {
            VideoDemux::Containr { packets, .. } => packets[index].sync,
            VideoDemux::Fragmented { packets } => packets[index].sync,
        }
    }

    fn read_packet(&mut self, index: usize) -> Result<&[u8]> {
        match self {
            VideoDemux::Containr { demuxer, packets, buf, .. } => {
                demuxer.read_packet_into(&packets[index], buf).context("reading MP4 video sample")?;
                Ok(buf.as_slice())
            }
            VideoDemux::Fragmented { packets } => Ok(&packets[index].data),
        }
    }

    /// Find the nearest keyframe at or before `target_secs`.
    fn keyframe_for(&self, target_secs: f64) -> usize {
        let target_us = (target_secs.max(0.0) * 1_000_000.0) as i64;
        let mut best = 0usize;
        for i in 0..self.len() {
            if self.is_sync(i) && self.packet_pts_us(i) <= target_us + 2_000 {
                best = i;
            }
        }
        best
    }
}

impl VideoPlayer {
    pub fn open(path: &Path, auto_play: bool, volume: f32, muted: bool) -> Result<Self> {
        let (meta, mut demux) = open_video_source(path)?;
        let volume = volume.clamp(0.0, 1.0);
        let frames = Arc::new(FrameSlot::default());

        // Prime decoder and publish frame 0 before starting audio so the first
        // picture appears immediately with zero black flash and tight A/V sync.
        let mut decoder = new_h264_decoder(&meta.avcc, meta.reorder_depth)?;
        let mut pkt_index = 0usize;
        let mut flushed = false;
        let mut queue: VecDeque<(VideoFrame, f64)> = VecDeque::new();
        decode_next_into_queue(&mut demux, &mut decoder, &meta, &mut pkt_index, &mut flushed, &mut queue);
        let mut initial_pts = 0.0f64;
        if let Some((first, pts)) = queue.pop_front() {
            frames.publish(first);
            initial_pts = pts.max(0.0);
        }

        let audio = AudioPlayer::open_for_video(path, auto_play, volume, muted);
        let has_audio = audio.is_some();
        let audio_clock = audio.as_ref().map(AudioPlayer::clock);

        let initial_state = if auto_play { PlayState::Playing } else { PlayState::Paused };
        let dims = {
            let ds = frames.display_size();
            if ds.0 > 0 && ds.1 > 0 { ds } else { meta.display_dimensions }
        };
        let shared = Arc::new((
            Mutex::new(Shared {
                desired_playing: auto_play,
                pending_seek: None,
                stop: false,
                snapshot: VideoSnapshot {
                    state: initial_state,
                    position_secs: initial_pts,
                    duration_secs: meta.duration_secs,
                    dimensions: dims,
                    has_audio,
                    volume,
                    muted,
                    frame_seq: frames.seq(),
                },
            }),
            Condvar::new(),
        ));

        let shared_w = Arc::clone(&shared);
        let frames_w = Arc::clone(&frames);
        let worker = std::thread::Builder::new()
            .name("sola-signal-video".into())
            .spawn(move || {
                worker_loop(
                    meta,
                    demux,
                    decoder,
                    pkt_index,
                    flushed,
                    queue,
                    initial_pts,
                    frames_w,
                    shared_w,
                    audio_clock,
                )
            })
            .ok();

        Ok(Self { shared, frames, audio, worker })
    }

    pub fn frame_slot(&self) -> Arc<FrameSlot> {
        Arc::clone(&self.frames)
    }

    pub fn snapshot(&self) -> VideoSnapshot {
        let mut snap = self.shared.0.lock().expect("video lock").snapshot.clone();
        snap.frame_seq = self.frames.seq();
        let ds = self.frames.display_size();
        if ds.0 > 0 && ds.1 > 0 {
            snap.dimensions = ds;
        }
        snap
    }

    pub fn play(&self) {
        let restart = {
            let (lock, cv) = &*self.shared;
            let mut g = lock.lock().expect("video lock");
            if matches!(g.snapshot.state, PlayState::Error(_)) {
                return;
            }
            let restart = g.snapshot.state == PlayState::Ended;
            if restart {
                g.pending_seek = Some(0.0);
                g.snapshot.position_secs = 0.0;
            }
            g.desired_playing = true;
            g.snapshot.state = PlayState::Playing;
            cv.notify_all();
            restart
        };
        if let Some(audio) = &self.audio {
            if restart {
                audio.seek(0.0);
            }
            audio.play();
        }
    }

    pub fn pause(&self) {
        {
            let (lock, cv) = &*self.shared;
            let mut g = lock.lock().expect("video lock");
            g.desired_playing = false;
            if g.snapshot.state == PlayState::Playing {
                g.snapshot.state = PlayState::Paused;
            }
            cv.notify_all();
        }
        if let Some(audio) = &self.audio {
            audio.pause();
        }
    }

    pub fn toggle(&self) {
        let playing = self.shared.0.lock().expect("video lock").snapshot.state == PlayState::Playing;
        if playing { self.pause() } else { self.play() }
    }

    pub fn seek(&self, secs: f64) {
        let clamped = {
            let (lock, cv) = &*self.shared;
            let mut g = lock.lock().expect("video lock");
            if matches!(g.snapshot.state, PlayState::Error(_)) {
                return;
            }
            let clamped = secs.clamp(0.0, g.snapshot.duration_secs.max(0.0));
            g.pending_seek = Some(clamped);
            g.snapshot.position_secs = clamped;
            if g.snapshot.state == PlayState::Ended {
                g.snapshot.state = if g.desired_playing { PlayState::Playing } else { PlayState::Paused };
            }
            cv.notify_all();
            clamped
        };
        if let Some(audio) = &self.audio {
            audio.seek(clamped);
        }
    }

    pub fn set_volume(&self, volume: f32) {
        let v = volume.clamp(0.0, 1.0);
        self.shared.0.lock().expect("video lock").snapshot.volume = v;
        if let Some(audio) = &self.audio {
            audio.set_volume(v);
        }
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.0.lock().expect("video lock").snapshot.muted = muted;
        if let Some(audio) = &self.audio {
            audio.set_muted(muted);
        }
    }

    pub fn stop(&mut self) {
        if let Some(audio) = self.audio.as_mut() {
            audio.stop();
        }
        {
            let (lock, cv) = &*self.shared;
            let mut g = lock.lock().expect("video lock");
            g.stop = true;
            g.desired_playing = false;
            cv.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn open_video_source(path: &Path) -> Result<(VideoMeta, VideoDemux)> {
    match containr::mp4::Demuxer::open_path(path) {
        Ok(demuxer) => open_containr(demuxer),
        Err(err) if is_fragmented_error(&err) => open_fragmented_symphonia(path),
        Err(err) => Err(anyhow!("Could not open MP4 file: {err}")),
    }
}

fn is_fragmented_error(err: &containr::Error) -> bool {
    match err {
        containr::Error::Fragmented { .. } => true,
        containr::Error::InFile { source, .. } => is_fragmented_error(source),
        _ => false,
    }
}

fn open_containr(demuxer: containr::mp4::Demuxer<BufReader<File>>) -> Result<(VideoMeta, VideoDemux)> {
    let video_tracks: Vec<&containr::Track> = demuxer
        .tracks()
        .iter()
        .filter(|t| t.kind == TrackKind::Video && !t.chapter_track)
        .collect();
    if video_tracks.is_empty() {
        bail!("No video track found in this file.");
    }

    // Prefer an H.264 track if multiple visual tracks exist (e.g. cover art + video).
    let track = video_tracks
        .iter()
        .copied()
        .find(|t| matches!(t.codec_config(), Some(CodecConfig::Avc(_))))
        .unwrap_or(video_tracks[0]);

    let avcc = match track.codec_config() {
        Some(CodecConfig::Avc(bytes)) => bytes.clone(),
        _ => {
            let codec_desc = track.codec().map_or_else(|| "unknown".into(), describe_fourcc);
            bail!("{codec_desc} video is not supported in-app yet.");
        }
    };

    let cfg = parse_avcc_config(&avcc).map_err(|e| anyhow!("Invalid H.264 decoder configuration: {e:?}"))?;
    let length_size = cfg.length_size;
    let sps_info = cfg.sps_nals.first().and_then(|sps| parse_sps_info(sps).ok());
    drop(cfg);

    let rotation = rotation_from_matrix(track.matrix);
    let (raw_w, raw_h) = sps_info
        .map(|s| (s.width, s.height))
        .or_else(|| track.video().map(|v| (v.width as u32, v.height as u32)))
        .unwrap_or((0, 0));
    let display_dimensions = if rotation % 2 == 1 { (raw_h, raw_w) } else { (raw_w, raw_h) };

    let (color_matrix, full_range) = resolve_color(track.colour(), sps_info, raw_w, raw_h);

    let timebase_num = track.timebase.num.max(1) as u64;
    let timebase_den = track.timebase.den.max(1) as u64;
    let track_duration_secs = track
        .duration
        .map(|d| (d as f64) * (timebase_num as f64) / (timebase_den as f64))
        .unwrap_or(0.0);
    let movie_duration_secs = if demuxer.movie_timescale() > 0 {
        demuxer.movie_duration() as f64 / demuxer.movie_timescale() as f64
    } else {
        0.0
    };

    let packets: Vec<ContainrPacket> = demuxer
        .track_packets(track.id)
        .map_err(|e| anyhow!("Reading MP4 sample table: {e}"))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| anyhow!("Reading MP4 sample table: {e}"))?;
    if packets.is_empty() {
        bail!("This MP4 video track has no frames.");
    }

    let min_pts = packets.iter().map(|p| p.pts).min().unwrap_or(0);
    let max_end_pts = packets
        .iter()
        .map(|p| p.pts.saturating_add(p.duration.unwrap_or(0) as i64))
        .max()
        .unwrap_or(min_pts);
    let packets_duration_secs =
        (max_end_pts.saturating_sub(min_pts) as f64) * (timebase_num as f64) / (timebase_den as f64);
    let duration_secs = packets_duration_secs.max(track_duration_secs).max(movie_duration_secs);

    let has_b_reorder = packets.iter().any(|p| p.dts.is_some_and(|dts| dts != p.pts));
    let reorder_depth = choose_reorder_depth(sps_info, has_b_reorder);

    let meta = VideoMeta {
        avcc,
        length_size,
        reorder_depth,
        color_matrix,
        full_range,
        rotation,
        display_dimensions,
        duration_secs,
    };
    let demux = VideoDemux::Containr {
        demuxer,
        packets,
        timebase_num,
        timebase_den,
        min_pts,
        buf: Vec::new(),
    };
    Ok((meta, demux))
}

fn open_fragmented_symphonia(path: &Path) -> Result<(VideoMeta, VideoDemux)> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| anyhow!("Could not open fragmented MP4: {e}"))?;

    let track = format
        .default_track(TrackType::Video)
        .ok_or_else(|| anyhow!("No video track found in this fragmented MP4."))?;
    let track_id = track.id;
    let time_base = track.time_base;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.video())
        .ok_or_else(|| anyhow!("Missing video codec parameters."))?;
    if params.codec != CODEC_ID_H264 {
        bail!("Unsupported video codec in fragmented MP4 (only H.264/AVC is supported in-app).");
    }
    let avcc = params
        .extra_data
        .first()
        .map(|e| e.data.to_vec())
        .ok_or_else(|| anyhow!("Fragmented MP4 is missing H.264 configuration (avcC)."))?;

    let cfg = parse_avcc_config(&avcc).map_err(|e| anyhow!("Invalid H.264 configuration: {e:?}"))?;
    let length_size = cfg.length_size;
    let sps_info = cfg.sps_nals.first().and_then(|sps| parse_sps_info(sps).ok());
    drop(cfg);
    let (w, h) = sps_info
        .map(|s| (s.width, s.height))
        .unwrap_or((params.width.unwrap_or(0) as u32, params.height.unwrap_or(0) as u32));
    let (color_matrix, full_range) = resolve_color(None, sps_info, w, h);

    let mut packets = Vec::new();
    let mut total_bytes = 0usize;
    let mut min_pts_us: Option<i64> = None;
    let mut max_end_us = 0i64;

    while let Ok(Some(pkt)) = format.next_packet() {
        if pkt.track_id != track_id {
            continue;
        }
        total_bytes += pkt.data.len();
        if total_bytes > MAX_FRAGMENTED_BYTES {
            bail!("Fragmented MP4 video exceeds the 128 MB in-app buffer limit.");
        }
        let pts_us = time_base
            .and_then(|tb| tb.calc_time(pkt.pts))
            .map_or(0, |t| t.as_micros() as i64);
        let dur_us = time_base
            .and_then(|tb| tb.calc_duration(pkt.dur))
            .map_or(33_333, |t| t.as_micros() as i64);
        min_pts_us = Some(min_pts_us.map_or(pts_us, |m| m.min(pts_us)));
        max_end_us = max_end_us.max(pts_us.saturating_add(dur_us));
        let sync = contains_idr(&pkt.data, length_size);
        packets.push(FragmentPacket { pts_us, sync, data: pkt.data });
    }
    if packets.is_empty() {
        bail!("This fragmented MP4 has no video frames.");
    }
    let min_pts = min_pts_us.unwrap_or(0);
    for pkt in &mut packets {
        pkt.pts_us = pkt.pts_us.saturating_sub(min_pts);
    }
    let duration_secs = (max_end_us.saturating_sub(min_pts)).max(0) as f64 / 1_000_000.0;

    let reorder_depth = choose_reorder_depth(sps_info, true);

    Ok((
        VideoMeta {
            avcc,
            length_size,
            reorder_depth,
            color_matrix,
            full_range,
            rotation: 0,
            display_dimensions: (w, h),
            duration_secs,
        },
        VideoDemux::Fragmented { packets },
    ))
}

fn contains_idr(sample: &[u8], length_size: usize) -> bool {
    parse_avcc(sample, length_size)
        .iter()
        .any(|nal| nal.nal_unit_type == rust_h264::nal::NalUnitType::SliceIdr)
}

fn describe_fourcc(cc: FourCc) -> String {
    match &cc.0 {
        b"hvc1" | b"hev1" => "HEVC (H.265)".into(),
        b"av01" => "AV1".into(),
        b"vp09" => "VP9".into(),
        b"vp08" => "VP8".into(),
        b"mp4v" => "MPEG-4 Part 2".into(),
        b"mjpa" | b"mjpb" | b"jpeg" => "Motion JPEG".into(),
        _ => format!("Codec '{cc}'"),
    }
}

/// Convert an MP4 `tkhd` 3×3 transform matrix (`[a, b, u, c, d, v, x, y, w]`)
/// into clockwise display rotation steps (`0` = 0°, `1` = 90°, `2` = 180°, `3` = 270°).
pub fn rotation_from_matrix(matrix: [i32; 9]) -> u32 {
    let a = matrix[0] as f64;
    let b = matrix[1] as f64;
    if a == 0.0 && b == 0.0 {
        return 0;
    }
    let degrees = b.atan2(a).to_degrees().rem_euclid(360.0);
    let quarter = (degrees / 90.0).round() as u32 % 4;
    quarter
}

fn resolve_color(
    container: Option<ContainerColour>,
    sps: Option<rust_h264::nal::SpsInfo>,
    width: u32,
    height: u32,
) -> (ColorMatrix, bool) {
    let matrix_code = container
        .and_then(|c| c.matrix)
        .filter(|&m| m != 2)
        .or_else(|| sps.map(|s| s.matrix).filter(|&m| m != 2));
    let matrix = match matrix_code {
        Some(1) | Some(9) => ColorMatrix::Bt709,
        Some(5) | Some(6) => ColorMatrix::Bt601,
        _ => {
            if height >= 720 || width >= 1280 { ColorMatrix::Bt709 } else { ColorMatrix::Bt601 }
        }
    };
    let full_range = container
        .and_then(|c| c.full_range)
        .or_else(|| sps.map(|s| s.full_range))
        .unwrap_or(false);
    (matrix, full_range)
}

fn choose_reorder_depth(sps: Option<rust_h264::nal::SpsInfo>, has_b_reorder: bool) -> usize {
    if let Some(s) = sps {
        if s.profile == 66 {
            return 1;
        }
        if let Some(max_reorder) = s.max_reorder_frames {
            return (max_reorder as usize).clamp(1, 16);
        }
    }
    if has_b_reorder { 6 } else { 1 }
}

fn new_h264_decoder(avcc: &[u8], reorder_depth: usize) -> Result<OrderedDecoder<i64>> {
    let cfg = parse_avcc_config(avcc).map_err(|e| anyhow!("Invalid avcC: {e:?}"))?;
    let mut decoder = OrderedDecoder::<i64>::with_max_depth(reorder_depth);
    for nal in cfg.sps_nals.iter().chain(cfg.pps_nals.iter()) {
        decoder
            .decode_nal_with_meta(nal, 0)
            .map_err(|e| anyhow!("H.264 parameter set decode failed: {e:?}"))?;
    }
    Ok(decoder)
}

fn convert_frame(frame: H264Frame, meta: &VideoMeta) -> VideoFrame {
    let chroma_width = frame.chroma_width();
    let chroma_height = frame.chroma_height();
    let (y, u, v) = if frame.bit_depth > 8 {
        (downshift_10bit(&frame.y), downshift_10bit(&frame.u), downshift_10bit(&frame.v))
    } else {
        (frame.y, frame.u, frame.v)
    };
    VideoFrame {
        width: frame.width,
        height: frame.height,
        chroma_width,
        chroma_height,
        y,
        u,
        v,
        color_matrix: meta.color_matrix,
        full_range: meta.full_range,
        rotation: meta.rotation,
        seq: 0,
    }
}

fn downshift_10bit(plane: &[u8]) -> Vec<u8> {
    plane
        .chunks_exact(2)
        .map(|b| (u16::from_le_bytes([b[0], b[1]]) >> 2).min(255) as u8)
        .collect()
}

fn decode_next_into_queue(
    demux: &mut VideoDemux,
    decoder: &mut OrderedDecoder<i64>,
    meta: &VideoMeta,
    pkt_index: &mut usize,
    flushed: &mut bool,
    queue: &mut VecDeque<(VideoFrame, f64)>,
) {
    while queue.len() < MAX_QUEUED_FRAMES {
        if *pkt_index < demux.len() {
            let idx = *pkt_index;
            *pkt_index += 1;
            let pts_us = demux.packet_pts_us(idx);
            let Ok(sample) = demux.read_packet(idx) else {
                continue;
            };
            for nal in parse_avcc(sample, meta.length_size) {
                match decoder.decode_nal_with_meta(&nal, pts_us) {
                    Ok(emitted) => {
                        for (frame, f_pts_us) in emitted {
                            queue.push_back((convert_frame(frame, meta), (f_pts_us as f64) / 1_000_000.0));
                        }
                    }
                    Err(e) => {
                        tracing::debug!("skipping H.264 NAL decode error at sample {idx}: {e:?}");
                    }
                }
            }
            if !queue.is_empty() {
                break;
            }
        } else if !*flushed {
            *flushed = true;
            for (frame, f_pts_us) in decoder.flush_with_meta() {
                queue.push_back((convert_frame(frame, meta), (f_pts_us as f64) / 1_000_000.0));
            }
            break;
        } else {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn worker_loop(
    meta: VideoMeta,
    mut demux: VideoDemux,
    mut decoder: OrderedDecoder<i64>,
    mut pkt_index: usize,
    mut flushed: bool,
    mut queue: VecDeque<(VideoFrame, f64)>,
    initial_pts: f64,
    frames: Arc<FrameSlot>,
    shared: Arc<(Mutex<Shared>, Condvar)>,
    audio_clock: Option<Arc<AudioClock>>,
) {
    let (lock, cv) = &*shared;
    let mut ended = false;
    let mut wall_origin_secs = initial_pts;
    let mut wall_origin_instant: Option<Instant> = None;

    loop {
        // Check stop, seek, or pause state.
        let (seek_req, playing) = {
            let mut g = lock.lock().expect("video lock");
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
                wall_origin_instant = None;
                g = cv.wait(g).expect("video wait");
            }
        };

        if let Some(target_secs) = seek_req {
            if let Ok(fresh) = new_h264_decoder(&meta.avcc, meta.reorder_depth) {
                decoder = fresh;
            }
            queue.clear();
            flushed = false;
            ended = false;
            pkt_index = demux.keyframe_for(target_secs);

            // Decode forward from the keyframe until we reach `target_secs`.
            let mut landed: Option<(VideoFrame, f64)> = None;
            loop {
                if lock.lock().expect("video lock").stop {
                    return;
                }
                // If another seek arrived while scrubbing, jump straight to it.
                if lock.lock().expect("video lock").pending_seek.is_some() {
                    break;
                }
                decode_next_into_queue(&mut demux, &mut decoder, &meta, &mut pkt_index, &mut flushed, &mut queue);
                let Some((frame, pts)) = queue.pop_front() else {
                    break;
                };
                if pts >= target_secs - 0.03 {
                    landed = Some((frame, pts));
                    break;
                }
                landed = Some((frame, pts));
            }
            if let Some((frame, pts)) = landed {
                frames.publish(frame);
                wall_origin_secs = pts.max(0.0);
                wall_origin_instant = playing.then(Instant::now);
                let mut g = lock.lock().expect("video lock");
                g.snapshot.position_secs = pts.max(0.0);
                g.snapshot.state = if g.desired_playing { PlayState::Playing } else { PlayState::Paused };
            }
            continue;
        }

        // Ensure at least one decoded frame is queued.
        if queue.is_empty() {
            decode_next_into_queue(&mut demux, &mut decoder, &meta, &mut pkt_index, &mut flushed, &mut queue);
        }

        let Some((_, next_pts)) = queue.front() else {
            ended = true;
            wall_origin_instant = None;
            let mut g = lock.lock().expect("video lock");
            g.desired_playing = false;
            g.snapshot.state = PlayState::Ended;
            g.snapshot.position_secs = meta.duration_secs;
            continue;
        };
        let next_pts = *next_pts;

        // Compute master playback clock: prefer active audio clock, fall back to monotonic wall clock.
        let clock_secs = match audio_clock.as_ref().and_then(|c| c.position_secs()) {
            Some(audio_pos) => {
                wall_origin_secs = audio_pos;
                wall_origin_instant = Some(Instant::now());
                audio_pos
            }
            None => {
                let start = *wall_origin_instant.get_or_insert_with(Instant::now);
                wall_origin_secs + start.elapsed().as_secs_f64()
            }
        };

        let delta = next_pts - clock_secs;
        if delta > 0.003 {
            let wait_for = Duration::from_secs_f64(delta.min(0.05));
            let mut g = lock.lock().expect("video lock");
            g.snapshot.position_secs = clock_secs.min(meta.duration_secs);
            if !g.stop && g.desired_playing && g.pending_seek.is_none() {
                let _ = cv.wait_timeout(g, wait_for);
            }
            continue;
        }

        // Frame is due! If multiple queued frames are already past due, present the latest due one.
        let mut to_show = queue.pop_front().expect("checked non-empty");
        while let Some((_, peek_pts)) = queue.front() {
            if *peek_pts <= clock_secs + 0.002 {
                to_show = queue.pop_front().expect("checked non-empty");
            } else {
                break;
            }
        }

        frames.publish(to_show.0);
        {
            let mut g = lock.lock().expect("video lock");
            g.snapshot.position_secs = clock_secs.max(to_show.1).min(meta.duration_secs.max(to_show.1));
        }

        // Keep lookahead topped up while between frames.
        if queue.len() < 2 && !flushed {
            decode_next_into_queue(&mut demux, &mut decoder, &meta, &mut pkt_index, &mut flushed, &mut queue);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tkhd_rotation_matrices() {
        const ONE: i32 = 1 << 16;
        assert_eq!(rotation_from_matrix([ONE, 0, 0, 0, ONE, 0, 0, 0, 1 << 30]), 0);
        assert_eq!(rotation_from_matrix([0, ONE, 0, -ONE, 0, 0, 0, 0, 1 << 30]), 1);
        assert_eq!(rotation_from_matrix([-ONE, 0, 0, 0, -ONE, 0, 0, 0, 1 << 30]), 2);
        assert_eq!(rotation_from_matrix([0, -ONE, 0, ONE, 0, 0, 0, 0, 1 << 30]), 3);
        assert_eq!(rotation_from_matrix([0; 9]), 0);
    }

    #[test]
    fn downshifts_10bit_samples_to_8bit() {
        let samples: Vec<u8> = [0u16, 512u16, 1020u16, 1023u16]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(downshift_10bit(&samples), vec![0, 128, 255, 255]);
    }

    #[test]
    fn frame_slot_swaps_display_size_on_quarter_turn() {
        let slot = FrameSlot::default();
        let seq = slot.publish(VideoFrame {
            width: 1920,
            height: 1080,
            chroma_width: 960,
            chroma_height: 540,
            y: vec![0; 4],
            u: vec![128; 1],
            v: vec![128; 1],
            color_matrix: ColorMatrix::Bt709,
            full_range: false,
            rotation: 1,
            seq: 0,
        });
        assert_eq!(seq, 1);
        assert_eq!(slot.display_size(), (1080, 1920));
    }

    #[test]
    fn describes_unsupported_codecs_clearly() {
        assert_eq!(describe_fourcc(FourCc(*b"hvc1")), "HEVC (H.265)");
        assert_eq!(describe_fourcc(FourCc(*b"av01")), "AV1");
        assert_eq!(describe_fourcc(FourCc(*b"vp09")), "VP9");
    }

    #[derive(Default)]
    struct TestBits {
        bytes: Vec<u8>,
        cur: u8,
        used: u8,
    }

    impl TestBits {
        fn u(&mut self, n: u8, val: u32) -> &mut Self {
            for shift in (0..n).rev() {
                self.cur = (self.cur << 1) | (((val >> shift) & 1) as u8);
                self.used += 1;
                if self.used == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.used = 0;
                }
            }
            self
        }

        fn ue(&mut self, val: u32) -> &mut Self {
            let code = val + 1;
            let bits = 32 - code.leading_zeros() as u8;
            let zeros = bits - 1;
            self.u(zeros, 0);
            self.u(bits, code)
        }

        fn se(&mut self, val: i32) -> &mut Self {
            let mapped = if val <= 0 { (-val * 2) as u32 } else { (val * 2 - 1) as u32 };
            self.ue(mapped)
        }

        fn align(&mut self) -> &mut Self {
            if self.used != 0 {
                self.u(8 - self.used, 0);
            }
            self
        }

        fn finish(mut self) -> Vec<u8> {
            self.u(1, 1); // rbsp_stop_one_bit
            self.align();
            self.bytes
        }
    }

    fn ebsp_nal(header: u8, rbsp: &[u8]) -> Vec<u8> {
        let mut out = vec![header];
        let mut zeros = 0u8;
        for &b in rbsp {
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            out.push(b);
        }
        out
    }

    fn make_test_mp4(path: &Path) {
        use containr::mp4::{MuxOptions, Muxer, PacketIn, SampleEntrySpec, TrackSpec, VisualCodec};

        // 16x16 Baseline profile SPS (profile=66, level=30, POC type=2).
        let mut sps_w = TestBits::default();
        sps_w
            .u(8, 66) // profile_idc = Baseline
            .u(8, 0xC0) // constraint flags
            .u(8, 30) // level_idc = 3.0
            .ue(0) // seq_parameter_set_id
            .ue(0) // log2_max_frame_num_minus4
            .ue(2) // pic_order_cnt_type = 2
            .ue(1) // max_num_ref_frames
            .u(1, 0) // gaps_in_frame_num_value_allowed_flag
            .ue(0) // pic_width_in_mbs_minus1 (16 px)
            .ue(0) // pic_height_in_map_units_minus1 (16 px)
            .u(1, 1) // frame_mbs_only_flag
            .u(1, 1) // direct_8x8_inference_flag
            .u(1, 0) // frame_cropping_flag
            .u(1, 0); // vui_parameters_present_flag
        let sps_nal = ebsp_nal(0x67, &sps_w.finish());

        // Minimal Baseline CAVLC PPS.
        let mut pps_w = TestBits::default();
        pps_w
            .ue(0) // pic_parameter_set_id
            .ue(0) // seq_parameter_set_id
            .u(1, 0) // entropy_coding_mode_flag = CAVLC
            .u(1, 0) // bottom_field_pic_order_in_frame_present_flag
            .ue(0) // num_slice_groups_minus1
            .ue(0) // num_ref_idx_l0_default_active_minus1
            .ue(0) // num_ref_idx_l1_default_active_minus1
            .u(1, 0) // weighted_pred_flag
            .u(2, 0) // weighted_bipred_idc
            .se(0) // pic_init_qp_minus26
            .se(0) // pic_init_qs_minus26
            .se(0) // chroma_qp_index_offset
            .u(1, 0) // deblocking_filter_control_present_flag
            .u(1, 0) // constrained_intra_pred_flag
            .u(1, 0); // redundant_pic_cnt_present_flag
        let pps_nal = ebsp_nal(0x68, &pps_w.finish());

        // Build AVCDecoderConfigurationRecord (avcC) with 4-byte NAL length prefixes.
        let mut avcc = vec![1, sps_nal[1], sps_nal[2], sps_nal[3], 0xFF, 0xE1];
        avcc.extend_from_slice(&(sps_nal.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&sps_nal);
        avcc.push(1);
        avcc.extend_from_slice(&(pps_nal.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&pps_nal);

        let make_idr_sample = |idr_pic_id: u32, fill: u8| -> Vec<u8> {
            let mut w = TestBits::default();
            w.ue(0) // first_mb_in_slice
                .ue(7) // slice_type = I (all I)
                .ue(0) // pic_parameter_set_id
                .u(4, 0) // frame_num = 0 (IDR)
                .ue(idr_pic_id) // idr_pic_id
                .u(1, 0) // no_output_of_prior_pics_flag
                .u(1, 0) // long_term_reference_flag
                .se(0) // slice_qp_delta
                .ue(25) // mb_type = I_PCM
                .align();
            // 256 Y + 64 U + 64 V = 384 raw samples
            for _ in 0..384 {
                w.u(8, fill as u32);
            }
            let nal = ebsp_nal(0x65, &w.finish());
            let mut sample = Vec::with_capacity(4 + nal.len());
            sample.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            sample.extend_from_slice(&nal);
            sample
        };

        let sample0 = make_idr_sample(0, 0x80);
        let sample1 = make_idr_sample(1, 0xC0);

        let file = File::create(path).expect("create mp4");
        let mut mux = Muxer::new(file, MuxOptions::default()).expect("muxer");
        let track = mux
            .add_track(TrackSpec::new(
                TrackKind::Video,
                1000,
                SampleEntrySpec::Visual { codec: VisualCodec::Avc, config: avcc, width: 16, height: 16 },
            ))
            .expect("add track");
        mux.write_packet(
            track,
            &PacketIn { data: &sample0, pts: 0, dts: 0, duration: Some(500), sync: true },
        )
        .expect("pkt 0");
        mux.write_packet(
            track,
            &PacketIn { data: &sample1, pts: 500, dts: 500, duration: Some(500), sync: true },
        )
        .expect("pkt 1");
        mux.finish().expect("finish mp4");
    }

    #[test]
    fn demuxes_decodes_and_seeks_real_h264_mp4_end_to_end() {
        let dir = std::env::temp_dir().join(format!("sola-signal-mp4-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mp4_path = dir.join("clip.mp4");
        make_test_mp4(&mp4_path);

        let mut player = VideoPlayer::open(&mp4_path, false, 1.0, false).expect("opens H.264 MP4");
        let slot = player.frame_slot();

        // Wait up to 2 s for the worker thread to publish frame 0.
        let deadline = Instant::now() + Duration::from_secs(2);
        while slot.seq() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(slot.seq() >= 1, "frame 0 was not published");
        assert_eq!(slot.display_size(), (16, 16));
        slot.with_latest(|f| {
            assert_eq!(f.width, 16);
            assert_eq!(f.height, 16);
            assert!(f.y.iter().all(|&b| b == 0x80), "frame 0 luma mismatch");
            assert!(f.u.iter().all(|&b| b == 0x80), "frame 0 U mismatch");
            assert!(f.v.iter().all(|&b| b == 0x80), "frame 0 V mismatch");
        })
        .expect("latest frame present");

        let snap = player.snapshot();
        assert!((snap.duration_secs - 1.0).abs() < 0.05, "expected ~1.0s, got {}", snap.duration_secs);
        assert_eq!(snap.state, PlayState::Paused);

        // Seek to frame 1 while paused and verify the worker immediately publishes frame 1.
        let prev_seq = slot.seq();
        player.seek(0.5);
        let deadline = Instant::now() + Duration::from_secs(2);
        while slot.seq() == prev_seq && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(slot.seq() > prev_seq, "seek did not publish frame 1");
        slot.with_latest(|f| {
            assert!(f.y.iter().all(|&b| b == 0xC0), "frame 1 luma mismatch");
        })
        .expect("latest frame present");

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
