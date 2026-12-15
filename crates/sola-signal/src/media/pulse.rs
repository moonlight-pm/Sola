//! PipeWire/PulseAudio playback sink loaded dynamically from `libpulse-simple.so.0`.
//!
//! Dynamic loading keeps `sola-signal` free of build-time C headers and lets playback
//! fail cleanly with a readable message if no audio daemon is reachable.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::OnceLock;

use anyhow::{Result, anyhow, bail};

const PA_STREAM_PLAYBACK: c_int = 1;
const PA_SAMPLE_FLOAT32LE: c_int = 5;

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type PaSimpleNewFn = unsafe extern "C" fn(
    server: *const c_char,
    name: *const c_char,
    dir: c_int,
    dev: *const c_char,
    stream_name: *const c_char,
    ss: *const PaSampleSpec,
    map: *const c_void,
    attr: *const PaBufferAttr,
    error: *mut c_int,
) -> *mut c_void;

type PaSimpleWriteFn = unsafe extern "C" fn(
    s: *mut c_void,
    data: *const c_void,
    bytes: usize,
    error: *mut c_int,
) -> c_int;

type PaSimpleFlushFn = unsafe extern "C" fn(s: *mut c_void, error: *mut c_int) -> c_int;
type PaSimpleDrainFn = unsafe extern "C" fn(s: *mut c_void, error: *mut c_int) -> c_int;
type PaSimpleGetLatencyFn = unsafe extern "C" fn(s: *mut c_void, error: *mut c_int) -> u64;
type PaSimpleFreeFn = unsafe extern "C" fn(s: *mut c_void);
type PaStrerrorFn = unsafe extern "C" fn(error: c_int) -> *const c_char;

struct PulseApi {
    new: PaSimpleNewFn,
    write: PaSimpleWriteFn,
    flush: PaSimpleFlushFn,
    drain: PaSimpleDrainFn,
    get_latency: PaSimpleGetLatencyFn,
    free: PaSimpleFreeFn,
    strerror: Option<PaStrerrorFn>,
}

static PULSE: OnceLock<std::result::Result<PulseApi, String>> = OnceLock::new();

fn api() -> Result<&'static PulseApi> {
    let loaded = PULSE.get_or_init(|| {
        // SAFETY: Loading the system's libpulse-simple shared library. The leaked handle
        // keeps the library mapped for the life of the process so function pointers stay valid.
        unsafe {
            let lib = libloading::Library::new("libpulse-simple.so.0")
                .or_else(|_| libloading::Library::new("libpulse-simple.so"))
                .map_err(|e| format!("libpulse-simple unavailable: {e}"))?;
            let leaked: &'static libloading::Library = Box::leak(Box::new(lib));
            let new = *leaked
                .get::<PaSimpleNewFn>(b"pa_simple_new\0")
                .map_err(|e| format!("pa_simple_new missing: {e}"))?;
            let write = *leaked
                .get::<PaSimpleWriteFn>(b"pa_simple_write\0")
                .map_err(|e| format!("pa_simple_write missing: {e}"))?;
            let flush = *leaked
                .get::<PaSimpleFlushFn>(b"pa_simple_flush\0")
                .map_err(|e| format!("pa_simple_flush missing: {e}"))?;
            let drain = *leaked
                .get::<PaSimpleDrainFn>(b"pa_simple_drain\0")
                .map_err(|e| format!("pa_simple_drain missing: {e}"))?;
            let get_latency = *leaked
                .get::<PaSimpleGetLatencyFn>(b"pa_simple_get_latency\0")
                .map_err(|e| format!("pa_simple_get_latency missing: {e}"))?;
            let free = *leaked
                .get::<PaSimpleFreeFn>(b"pa_simple_free\0")
                .map_err(|e| format!("pa_simple_free missing: {e}"))?;
            let strerror = leaked.get::<PaStrerrorFn>(b"pa_strerror\0").ok().map(|s| *s);
            Ok(PulseApi { new, write, flush, drain, get_latency, free, strerror })
        }
    });
    loaded.as_ref().map_err(|e| anyhow!("{e}"))
}

fn error_string(api: &PulseApi, code: c_int) -> String {
    if let Some(strerror) = api.strerror {
        // SAFETY: `pa_strerror` returns a static C string for any PulseAudio error code.
        let ptr = unsafe { strerror(code) };
        if !ptr.is_null() {
            return unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        }
    }
    format!("PulseAudio error {code}")
}

/// An open float32-LE PulseAudio/PipeWire playback stream.
pub struct PulseSink {
    api: &'static PulseApi,
    raw: *mut c_void,
    channels: u8,
    rate: u32,
}

// SAFETY: PulseAudio `pa_simple` handle is exclusively owned by `PulseSink` and never shared
// across threads concurrently.
unsafe impl Send for PulseSink {}

impl PulseSink {
    pub fn open(stream_name: &str, rate: u32, channels: u8) -> Result<Self> {
        let api = api()?;
        if rate == 0 || channels == 0 {
            bail!("invalid audio format ({rate} Hz, {channels} ch)");
        }
        let app = CString::new("Sola Signal")?;
        let stream = CString::new(stream_name.replace('\0', ""))?;
        let ss = PaSampleSpec { format: PA_SAMPLE_FLOAT32LE, rate, channels };
        // ~50 ms target buffer for crisp pause/seek response and tight A/V sync.
        let tlength = ((rate as u64 * channels as u64 * 4 * 50) / 1000).clamp(2048, 256 * 1024) as u32;
        let attr = PaBufferAttr {
            maxlength: u32::MAX,
            tlength,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: u32::MAX,
        };
        let mut err: c_int = 0;
        // SAFETY: All pointers are valid for the duration of the call.
        let raw = unsafe {
            (api.new)(
                ptr::null(),
                app.as_ptr(),
                PA_STREAM_PLAYBACK,
                ptr::null(),
                stream.as_ptr(),
                &ss,
                ptr::null(),
                &attr,
                &mut err,
            )
        };
        if raw.is_null() {
            bail!("Could not open audio output: {}", error_string(api, err));
        }
        Ok(Self { api, raw, channels, rate })
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> u8 {
        self.channels
    }

    /// Write interleaved `f32` samples to the audio device.
    pub fn write_f32(&mut self, samples: &[f32]) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        let bytes = bytemuck::cast_slice::<f32, u8>(samples);
        let mut err: c_int = 0;
        // SAFETY: `raw` is live and `bytes` is readable for `bytes.len()`.
        let rc = unsafe { (self.api.write)(self.raw, bytes.as_ptr().cast(), bytes.len(), &mut err) };
        if rc < 0 {
            bail!("Audio write failed: {}", error_string(self.api, err));
        }
        Ok(())
    }

    /// Drop any queued samples immediately (on pause, seek, or stop).
    pub fn flush(&mut self) {
        let mut err: c_int = 0;
        // SAFETY: `raw` is live.
        unsafe {
            let _ = (self.api.flush)(self.raw, &mut err);
        }
    }

    /// Wait until all queued samples have played out (at end-of-stream).
    pub fn drain(&mut self) {
        let mut err: c_int = 0;
        // SAFETY: `raw` is live.
        unsafe {
            let _ = (self.api.drain)(self.raw, &mut err);
        }
    }

    /// Current playback latency in microseconds (how far ahead writes are of the speakers).
    pub fn latency_us(&mut self) -> u64 {
        let mut err: c_int = 0;
        // SAFETY: `raw` is live.
        let latency = unsafe { (self.api.get_latency)(self.raw, &mut err) };
        if err != 0 { 0 } else { latency }
    }
}

impl Drop for PulseSink {
    fn drop(&mut self) {
        self.flush();
        // SAFETY: `raw` was returned by `pa_simple_new` and is freed exactly once.
        unsafe {
            (self.api.free)(self.raw);
        }
    }
}
