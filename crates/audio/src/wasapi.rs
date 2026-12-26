//! Windows WASAPI loopback audio capture (`AUDCLNT_STREAMFLAGS_LOOPBACK`) with
//! RAII COM lifecycle management, near-zero idle CPU usage, and device-change recovery.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AudioSessionStateActive, IAudioCaptureClient, IAudioClient,
    IAudioSessionControl2, IAudioSessionEnumerator, IAudioSessionManager2, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole,
    eMultimedia, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::{GUID, Interface, Owned, PWSTR};

use crate::fft::{AudioSpectrumSnapshot, SpectrumAnalyzer};

/// `WAVE_FORMAT_PCM` (`0x0001`).
const WAVE_FORMAT_PCM_TAG: u16 = 0x0001;
/// `WAVE_FORMAT_IEEE_FLOAT` (`0x0003`).
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
/// `WAVE_FORMAT_EXTENSIBLE` (`0xFFFE`).
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` (`00000003-0000-0010-8000-00aa00389b71`).
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
/// `KSDATAFORMAT_SUBTYPE_PCM` (`00000001-0000-0010-8000-00aa00389b71`).
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);

/// RAII guard for COM apartment initialization on the WASAPI worker thread.
struct ComApartmentGuard {
    should_uninit: bool,
}

impl ComApartmentGuard {
    fn init_mta() -> Result<Self, String> {
        // SAFETY: `CoInitializeEx(None, COINIT_MULTITHREADED)` initializes COM on the current
        // worker thread and is paired with `CoUninitialize()` in `Drop`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else {
            Err(format!("CoInitializeEx failed: {hr:?}"))
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired with a successful `CoInitializeEx` call on the same thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// RAII guard for COM task-memory buffers returned by `IAudioClient::GetMixFormat`.
struct CoTaskMemGuard<T> {
    ptr: *mut T,
}

impl<T> CoTaskMemGuard<T> {
    const fn new(ptr: *mut T) -> Self {
        Self { ptr }
    }

    const fn as_ptr(&self) -> *const T {
        self.ptr
    }
}

impl<T> Drop for CoTaskMemGuard<T> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `ptr` was allocated by COM (`CoTaskMemAlloc` inside `GetMixFormat`)
            // and is freed exactly once here.
            unsafe {
                CoTaskMemFree(Some(self.ptr.cast::<c_void>()));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleEncoding {
    Float32,
    Int16,
    Int24Packed,
    Int32,
    Unsupported,
}

/// Live background WASAPI loopback capture producing Wallpaper Engine–compatible stereo FFT data.
pub struct WasapiLoopbackCapture {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    wake: Arc<(Mutex<()>, Condvar)>,
    snapshot: Arc<Mutex<AudioSpectrumSnapshot>>,
    thread: Option<JoinHandle<()>>,
}

impl WasapiLoopbackCapture {
    /// Starts capturing the default Windows render endpoint in loopback mode on a low-overhead
    /// background thread.
    ///
    /// Never fails hard if no audio device is present: it simply reports silence and retries
    /// periodically until a render endpoint becomes available.
    #[must_use]
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(()), Condvar::new()));
        let snapshot = Arc::new(Mutex::new(AudioSpectrumSnapshot::SILENT));

        let stop_bg = Arc::clone(&stop);
        let paused_bg = Arc::clone(&paused);
        let wake_bg = Arc::clone(&wake);
        let snap_bg = Arc::clone(&snapshot);
        let thread = thread::Builder::new()
            .name("frame-audio-wasapi".to_string())
            .spawn(move || capture_thread_main(stop_bg, paused_bg, wake_bg, snap_bg))
            .ok();

        Self {
            stop,
            paused,
            wake,
            snapshot,
            thread,
        }
    }

    /// Pauses or resumes WASAPI loopback capture and FFT processing (stopping the Windows
    /// `IAudioClient` stream while paused so fullscreen games incur zero background FFT CPU).
    pub fn set_paused(&self, paused: bool) {
        let prev = self.paused.swap(paused, Ordering::AcqRel);
        if prev != paused {
            let (lock, cvar) = &*self.wake;
            if let Ok(_g) = lock.lock() {
                cvar.notify_all();
            }
        }
    }

    /// Returns the latest stereo 64-band FFT spectrum snapshot (non-blocking, fast copy).
    #[must_use]
    pub fn snapshot(&self) -> AudioSpectrumSnapshot {
        self.snapshot
            .lock()
            .map(|g| *g)
            .unwrap_or(AudioSpectrumSnapshot::SILENT)
    }

    /// Signals the background capture thread to stop and waits for clean shutdown.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let (lock, cvar) = &*self.wake;
        if let Ok(_g) = lock.lock() {
            cvar.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WasapiLoopbackCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wait_for_wake(wake: &(Mutex<()>, Condvar), duration: Duration) {
    let (lock, cvar) = wake;
    if let Ok(guard) = lock.lock() {
        let _ = cvar.wait_timeout(guard, duration);
    }
}

fn capture_thread_main(
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    wake: Arc<(Mutex<()>, Condvar)>,
    shared_snap: Arc<Mutex<AudioSpectrumSnapshot>>,
) {
    let Ok(_com) = ComApartmentGuard::init_mta() else {
        tracing::warn!("WASAPI audio thread failed to initialize COM; audio spectrum disabled");
        return;
    };

    while !stop.load(Ordering::Acquire) {
        if paused.load(Ordering::Acquire) {
            wait_for_wake(&wake, Duration::from_millis(500));
            continue;
        }
        if let Err(err) = run_capture_session(&stop, &paused, &wake, &shared_snap) {
            tracing::debug!(error = %err, "WASAPI loopback session ended; retrying if active");
            if let Ok(mut guard) = shared_snap.lock() {
                *guard = AudioSpectrumSnapshot::SILENT;
            }
            if !stop.load(Ordering::Acquire) {
                wait_for_wake(&wake, Duration::from_secs(1));
            }
        }
    }
}

fn run_capture_session(
    stop: &Arc<AtomicBool>,
    paused: &Arc<AtomicBool>,
    wake: &Arc<(Mutex<()>, Condvar)>,
    shared_snap: &Arc<Mutex<AudioSpectrumSnapshot>>,
) -> Result<(), String> {
    // SAFETY: COM is initialized on this thread via `ComApartmentGuard`.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator): {e}"))?;

    // Prefer `eMultimedia` (music/video/browser apps) and fall back to `eConsole`.
    let device = get_default_render_device(&enumerator)?;
    let active_device_id = read_device_id(&device);

    // SAFETY: `device` is a valid `IMMDevice` interface pointer.
    let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("IMMDevice::Activate(IAudioClient): {e}"))?;

    // SAFETY: `GetMixFormat` returns a COM-allocated `WAVEFORMATEX*` freed by `CoTaskMemGuard`.
    let raw_fmt = unsafe { audio_client.GetMixFormat() }
        .map_err(|e| format!("IAudioClient::GetMixFormat: {e}"))?;
    let fmt_guard = CoTaskMemGuard::new(raw_fmt);

    // SAFETY: `raw_fmt` is non-null after `GetMixFormat` succeeded; reading packed struct fields
    // via `read_unaligned` is safe regardless of struct alignment.
    let (channels, sample_rate, bits_per_sample, encoding) =
        unsafe { inspect_wave_format(fmt_guard.as_ptr()) };
    if channels == 0 || encoding == SampleEncoding::Unsupported {
        return Err(format!(
            "Unsupported WASAPI mix format (ch={channels}, sr={sample_rate}, bps={bits_per_sample})"
        ));
    }

    // 100 ms buffer (100-ns reference time units: 1_000_000 = 100 ms).
    let buffer_duration_hns: i64 = 1_000_000;
    // SAFETY: `fmt_guard.as_ptr()` is valid for the duration of `Initialize`.
    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            buffer_duration_hns,
            0,
            fmt_guard.as_ptr(),
            None,
        )
    }
    .map_err(|e| format!("IAudioClient::Initialize(LOOPBACK): {e}"))?;

    // SAFETY: `audio_client` was successfully initialized above.
    let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
        .map_err(|e| format!("IAudioClient::GetService(IAudioCaptureClient): {e}"))?;

    // SAFETY: Starts WASAPI loopback capture on the initialized client.
    unsafe { audio_client.Start() }.map_err(|e| format!("IAudioClient::Start: {e}"))?;

    let mut analyzer = SpectrumAnalyzer::new(sample_rate);
    let mut scratch_lr: Vec<f32> = Vec::with_capacity(4096);
    let mut was_silent = true;
    let mut stream_paused = false;
    let mut last_device_check = Instant::now();

    while !stop.load(Ordering::Acquire) {
        if paused.load(Ordering::Acquire) {
            if !stream_paused {
                stream_paused = true;
                // SAFETY: Suspends loopback capture while wallpaper is paused (0% FFT CPU).
                let _ = unsafe { audio_client.Stop() };
                if let Ok(mut guard) = shared_snap.lock() {
                    *guard = AudioSpectrumSnapshot::SILENT;
                }
                was_silent = true;
            }
            wait_for_wake(wake, Duration::from_millis(500));
            continue;
        }
        if stream_paused {
            stream_paused = false;
            // SAFETY: Resumes loopback capture after wallpaper unpauses.
            if let Err(e) = unsafe { audio_client.Start() } {
                return Err(format!("IAudioClient::Start(resume): {e}"));
            }
        }
        // Detect Windows default playback device changes (e.g. speakers -> headphones / USB DAC)
        // even when Windows keeps the previous render endpoint alive and silent without raising
        // `AUDCLNT_E_DEVICE_INVALIDATED`.
        if last_device_check.elapsed() >= Duration::from_millis(1500) {
            last_device_check = Instant::now();
            if let Ok(cur_dev) = get_default_render_device(&enumerator) {
                let cur_id = read_device_id(&cur_dev);
                if cur_id.is_some() && cur_id != active_device_id {
                    // SAFETY: Stop the old loopback client before reconnecting to the new default device.
                    let _ = unsafe { audio_client.Stop() };
                    return Err("default audio endpoint changed".to_string());
                }
            }
        }
        let mut received_audio = false;

        loop {
            // SAFETY: `capture_client` is active and valid on this COM thread.
            let packet_frames = match unsafe { capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                    // SAFETY: Stop client before dropping and reconnecting.
                    let _ = unsafe { audio_client.Stop() };
                    return Err("audio device invalidated".to_string());
                }
                Err(e) => {
                    // SAFETY: Best-effort stop on unexpected capture error.
                    let _ = unsafe { audio_client.Stop() };
                    return Err(format!("GetNextPacketSize: {e}"));
                }
            };
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;

            // SAFETY: Output pointers are valid stack locations; `ReleaseBuffer` is called right after.
            let get_res = unsafe {
                capture_client.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
            };
            if let Err(e) = get_res {
                // SAFETY: Best-effort stop on buffer acquisition failure.
                let _ = unsafe { audio_client.Stop() };
                return Err(format!("GetBuffer: {e}"));
            }

            let frames = num_frames as usize;
            let silent_flag = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            if frames > 0 {
                if silent_flag || data_ptr.is_null() {
                    analyzer.push_silence(frames);
                } else {
                    scratch_lr.clear();
                    // SAFETY: WASAPI guarantees `data_ptr` holds `frames * channels * (bits_per_sample / 8)`
                    // valid bytes until `ReleaseBuffer(num_frames)` is called below.
                    unsafe {
                        decode_to_stereo_f32(data_ptr, frames, channels, encoding, &mut scratch_lr);
                    }
                    analyzer.push_stereo(&scratch_lr);
                    received_audio = true;
                }
            }

            // SAFETY: Releases the exact buffer acquired from `GetBuffer` above.
            let _ = unsafe { capture_client.ReleaseBuffer(num_frames) };
        }

        if received_audio {
            let snap = analyzer.compute_snapshot();
            was_silent = snap.is_silent();
            if let Ok(mut guard) = shared_snap.lock() {
                *guard = snap;
            }
        } else if !was_silent {
            // Smoothly decay bars to zero, then skip FFT work entirely during silence (`0%` CPU).
            let snap = analyzer.decay_silence();
            was_silent = snap.is_silent();
            if let Ok(mut guard) = shared_snap.lock() {
                *guard = snap;
            }
        }

        // Back off from ~62 Hz to 20 Hz during sustained silence (safe inside the 100 ms
        // WASAPI loopback buffer) and wake immediately via `Condvar` on pause/stop.
        let sleep_ms = if was_silent { 50 } else { 16 };
        wait_for_wake(wake, Duration::from_millis(sleep_ms));
    }

    // SAFETY: Cleanly stops the active audio stream before releasing COM interfaces.
    let _ = unsafe { audio_client.Stop() };
    Ok(())
}

fn get_default_render_device(enumerator: &IMMDeviceEnumerator) -> Result<IMMDevice, String> {
    // SAFETY: `enumerator` is a valid COM interface pointer on this MTA thread.
    unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) }
        .or_else(|_| {
            // SAFETY: Fallback to `eConsole` when no distinct `eMultimedia` endpoint exists.
            unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        })
        .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))
}

fn read_device_id(device: &IMMDevice) -> Option<String> {
    // SAFETY: `device` is a valid `IMMDevice` pointer; `GetId` allocates a `CoTaskMem` UTF-16 string.
    let pwstr = unsafe { device.GetId() }.ok()?;
    let guard = CoTaskMemGuard::new(pwstr.0);
    if pwstr.is_null() {
        return None;
    }
    // SAFETY: `pwstr` is a valid null-terminated UTF-16 string until `guard` drops.
    let s = unsafe { pwstr.to_string() }.ok();
    drop(guard);
    s
}

/// Inspects a COM `WAVEFORMATEX*` (and optional `WAVEFORMATEXTENSIBLE` subformat GUID).
///
/// # Safety
/// `ptr` must point to a valid `WAVEFORMATEX` (and `WAVEFORMATEXTENSIBLE` when `wFormatTag == 0xFFFE`).
unsafe fn inspect_wave_format(ptr: *const WAVEFORMATEX) -> (usize, u32, u16, SampleEncoding) {
    // SAFETY: Caller guarantees `ptr` points to a valid `WAVEFORMATEX`.
    let base = unsafe { std::ptr::read_unaligned(ptr) };
    let channels = base.nChannels as usize;
    let sample_rate = base.nSamplesPerSec;
    let bits = base.wBitsPerSample;

    let encoding = match base.wFormatTag {
        WAVE_FORMAT_IEEE_FLOAT_TAG if bits == 32 => SampleEncoding::Float32,
        WAVE_FORMAT_PCM_TAG if bits == 16 => SampleEncoding::Int16,
        WAVE_FORMAT_PCM_TAG if bits == 24 => SampleEncoding::Int24Packed,
        WAVE_FORMAT_PCM_TAG if bits == 32 => SampleEncoding::Int32,
        WAVE_FORMAT_EXTENSIBLE_TAG if base.cbSize >= 22 => {
            // SAFETY: `wFormatTag == WAVE_FORMAT_EXTENSIBLE` and `cbSize >= 22` guarantees
            // a full `WAVEFORMATEXTENSIBLE` struct is readable at `ptr`.
            let ext = unsafe { std::ptr::read_unaligned(ptr.cast::<WAVEFORMATEXTENSIBLE>()) };
            let sub = ext.SubFormat;
            if sub == SUBTYPE_IEEE_FLOAT && bits == 32 {
                SampleEncoding::Float32
            } else if sub == SUBTYPE_PCM && bits == 16 {
                SampleEncoding::Int16
            } else if sub == SUBTYPE_PCM && bits == 24 {
                SampleEncoding::Int24Packed
            } else if sub == SUBTYPE_PCM && bits == 32 {
                SampleEncoding::Int32
            } else {
                SampleEncoding::Unsupported
            }
        }
        _ => SampleEncoding::Unsupported,
    };

    (channels, sample_rate, bits, encoding)
}

/// Converts raw interleaved WASAPI capture frames into interleaved stereo `f32` (`[-1, 1]`).
///
/// # Safety
/// `data_ptr` must be valid for `frames * channels * sample_bytes` bytes.
unsafe fn decode_to_stereo_f32(
    data_ptr: *const u8,
    frames: usize,
    channels: usize,
    encoding: SampleEncoding,
    out_lr: &mut Vec<f32>,
) {
    out_lr.reserve(frames * 2);
    match encoding {
        SampleEncoding::Float32 => {
            let total_bytes = frames * channels * 4;
            // SAFETY: Caller guarantees `data_ptr` has `total_bytes` valid readable bytes.
            let bytes = unsafe { std::slice::from_raw_parts(data_ptr, total_bytes) };
            for f in 0..frames {
                let base = f * channels * 4;
                let l = f32::from_le_bytes([
                    bytes[base],
                    bytes[base + 1],
                    bytes[base + 2],
                    bytes[base + 3],
                ]);
                let r = if channels >= 2 {
                    f32::from_le_bytes([
                        bytes[base + 4],
                        bytes[base + 5],
                        bytes[base + 6],
                        bytes[base + 7],
                    ])
                } else {
                    l
                };
                out_lr.push(l);
                out_lr.push(r);
            }
        }
        SampleEncoding::Int16 => {
            let total_bytes = frames * channels * 2;
            // SAFETY: Caller guarantees `data_ptr` has `total_bytes` valid readable bytes.
            let bytes = unsafe { std::slice::from_raw_parts(data_ptr, total_bytes) };
            const INV_I16: f32 = 1.0 / 32768.0;
            for f in 0..frames {
                let base = f * channels * 2;
                let l = f32::from(i16::from_le_bytes([bytes[base], bytes[base + 1]])) * INV_I16;
                let r = if channels >= 2 {
                    f32::from(i16::from_le_bytes([bytes[base + 2], bytes[base + 3]])) * INV_I16
                } else {
                    l
                };
                out_lr.push(l);
                out_lr.push(r);
            }
        }
        SampleEncoding::Int24Packed => {
            let total_bytes = frames * channels * 3;
            // SAFETY: Caller guarantees `data_ptr` has `total_bytes` valid readable bytes.
            let bytes = unsafe { std::slice::from_raw_parts(data_ptr, total_bytes) };
            const INV_I24: f32 = 1.0 / 8_388_608.0;
            let decode_i24 = |off: usize| -> f32 {
                let raw = i32::from_le_bytes([0, bytes[off], bytes[off + 1], bytes[off + 2]]) >> 8;
                (raw as f32) * INV_I24
            };
            for f in 0..frames {
                let base = f * channels * 3;
                let l = decode_i24(base);
                let r = if channels >= 2 {
                    decode_i24(base + 3)
                } else {
                    l
                };
                out_lr.push(l);
                out_lr.push(r);
            }
        }
        SampleEncoding::Int32 => {
            let total_bytes = frames * channels * 4;
            // SAFETY: Caller guarantees `data_ptr` has `total_bytes` valid readable bytes.
            let bytes = unsafe { std::slice::from_raw_parts(data_ptr, total_bytes) };
            const INV_I32: f32 = 1.0 / 2_147_483_648.0;
            for f in 0..frames {
                let base = f * channels * 4;
                let l = (i32::from_le_bytes([
                    bytes[base],
                    bytes[base + 1],
                    bytes[base + 2],
                    bytes[base + 3],
                ]) as f32)
                    * INV_I32;
                let r = if channels >= 2 {
                    (i32::from_le_bytes([
                        bytes[base + 4],
                        bytes[base + 5],
                        bytes[base + 6],
                        bytes[base + 7],
                    ]) as f32)
                        * INV_I32
                } else {
                    l
                };
                out_lr.push(l);
                out_lr.push(r);
            }
        }
        SampleEncoding::Unsupported => {}
    }
}

/// Lightweight background WASAPI session monitor that detects whether any other Windows
/// application is actively outputting sound (for "Mute wallpaper when another app plays audio").
pub struct OtherAudioMonitor {
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<()>, Condvar)>,
    other_playing: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl OtherAudioMonitor {
    /// Starts polling the default render endpoint's active audio sessions at ~1.5 Hz on a
    /// dedicated MTA COM thread (`~0.0%` CPU, safe alongside STA WebView2 threads).
    #[must_use]
    pub fn start() -> Self {
        Self::start_ignoring(Vec::new())
    }

    /// Like [`Self::start`], but sound from the `ignored` executables (e.g. `"signalrgb.exe"`)
    /// never counts as another app playing.
    ///
    /// Apps that capture the output through WASAPI loopback (RGB sync, Bluetooth streamers) own a
    /// session whose meter mirrors the whole mix, wallpaper included. Without an exemption the
    /// wallpaper hears itself through them and keeps muting and unmuting.
    #[must_use]
    pub fn start_ignoring(ignored: Vec<String>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(()), Condvar::new()));
        let other_playing = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let wake_bg = Arc::clone(&wake);
        let playing_bg = Arc::clone(&other_playing);
        let current_pid = std::process::id();
        // Workers on other monitors are this same executable: two wallpapers with sound must not
        // mute each other.
        let mut ignored = ignored;
        ignored.extend(
            std::env::current_exe()
                .ok()
                .and_then(|p| Some(p.file_name()?.to_str()?.to_string())),
        );

        let thread = thread::Builder::new()
            .name("frame-audio-session-watch".to_string())
            .spawn(move || {
                other_audio_thread_main(stop_bg, wake_bg, playing_bg, current_pid, &ignored);
            })
            .ok();

        Self {
            stop,
            wake,
            other_playing,
            thread,
        }
    }

    /// Returns `true` if another process is currently outputting audible audio.
    #[must_use]
    pub fn is_other_app_playing(&self) -> bool {
        self.other_playing.load(Ordering::Acquire)
    }

    /// Stops the background session monitor thread cleanly.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let (lock, cvar) = &*self.wake;
        if let Ok(_g) = lock.lock() {
            cvar.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for OtherAudioMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn other_audio_thread_main(
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<()>, Condvar)>,
    other_playing: Arc<AtomicBool>,
    current_pid: u32,
    ignored: &[String],
) {
    let Ok(_com) = ComApartmentGuard::init_mta() else {
        return;
    };

    let own_name = process_exe_name(current_pid);
    while !stop.load(Ordering::Acquire) {
        let active =
            poll_other_audio_sessions(current_pid, ignored, own_name.as_deref()).unwrap_or(false);
        other_playing.store(active, Ordering::Release);
        wait_for_wake(&wake, Duration::from_millis(750));
    }
}

/// `.exe` basename of a running process, if it can be queried.
pub(crate) fn process_exe_name(pid: u32) -> Option<String> {
    // SAFETY: `OpenProcess` returns an owned handle that `Owned` closes on drop.
    let process =
        unsafe { Owned::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?) };
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `process` is a live handle and `len` holds the capacity of `buf` in UTF-16 units.
    unsafe {
        QueryFullProcessImageNameW(
            *process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    path.rsplit('\\').next().map(ToString::to_string)
}

/// Every running process as `(id, parent id, executable name)`.
fn running_processes() -> Vec<(u32, u32, String)> {
    let mut processes = Vec::new();
    // SAFETY: the snapshot handle is owned and closed on drop.
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return processes;
    };
    // SAFETY: `snapshot` is a fresh handle that nothing else closes.
    let snapshot = unsafe { Owned::new(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..PROCESSENTRY32W::default()
    };
    // SAFETY: `entry` carries its size and is writable for the whole walk.
    let mut more = unsafe { Process32FirstW(*snapshot, &mut entry) }.is_ok();
    while more {
        let length = entry
            .szExeFile
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(entry.szExeFile.len());
        processes.push((
            entry.th32ProcessID,
            entry.th32ParentProcessID,
            String::from_utf16_lossy(&entry.szExeFile[..length]),
        ));
        // SAFETY: as above.
        more = unsafe { Process32NextW(*snapshot, &mut entry) }.is_ok();
    }
    processes
}

/// Whether one of the processes that started `pid` runs `name`. A web wallpaper's sound comes from
/// the WebView2 processes its worker started, not from the worker itself (#157).
fn was_started_by(pid: u32, name: &str, processes: &[(u32, u32, String)]) -> bool {
    let mut child = pid;
    // A browser is a few processes deep; the bound also ends a loop made by reused ids.
    for _ in 0..8 {
        let Some(&(_, parent, _)) = processes.iter().find(|(id, _, _)| *id == child) else {
            return false;
        };
        if processes
            .iter()
            .any(|(id, _, exe)| *id == parent && exe.eq_ignore_ascii_case(name))
        {
            return true;
        }
        child = parent;
    }
    false
}

fn is_ignored_exe(exe: &str, ignored: &[String]) -> bool {
    ignored.iter().any(|name| name.eq_ignore_ascii_case(exe))
}

fn poll_other_audio_sessions(
    current_pid: u32,
    ignored: &[String],
    own_name: Option<&str>,
) -> Result<bool, String> {
    // SAFETY: COM is initialized in MTA on this worker thread via `ComApartmentGuard`.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator): {e}"))?;
    // SAFETY: `enumerator` is a valid COM interface pointer.
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))?;
    // SAFETY: `device` is a valid `IMMDevice` pointer.
    let session_mgr: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("IMMDevice::Activate(IAudioSessionManager2): {e}"))?;
    // SAFETY: `session_mgr` is a valid `IAudioSessionManager2` pointer.
    let sessions: IAudioSessionEnumerator = unsafe { session_mgr.GetSessionEnumerator() }
        .map_err(|e| format!("GetSessionEnumerator: {e}"))?;
    // SAFETY: `sessions` is a valid `IAudioSessionEnumerator` pointer.
    let count = unsafe { sessions.GetCount() }.unwrap_or(0);

    for idx in 0..count {
        // SAFETY: `idx < count` on live `IAudioSessionEnumerator`.
        let Ok(ctrl) = (unsafe { sessions.GetSession(idx) }) else {
            continue;
        };
        // SAFETY: `ctrl` is a valid `IAudioSessionControl`.
        let Ok(state) = (unsafe { ctrl.GetState() }) else {
            continue;
        };
        if state != AudioSessionStateActive {
            continue;
        }
        let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
            continue;
        };
        // Ignore Windows system sounds session and our own worker process.
        // SAFETY: `ctrl2` is a valid `IAudioSessionControl2` interface pointer.
        if unsafe { ctrl2.IsSystemSoundsSession() } == S_OK {
            continue;
        }
        // SAFETY: `ctrl2` is a valid `IAudioSessionControl2` interface pointer.
        let pid = unsafe { ctrl2.GetProcessId() }.unwrap_or(0);
        if pid == 0 || pid == current_pid {
            continue;
        }
        // Verify the active session is actually emitting sound (> -54 dB) so paused media tabs
        // with open audio streams do not falsely mute the wallpaper.
        if let Ok(meter) = ctrl2.cast::<IAudioMeterInformation>() {
            // SAFETY: `meter` is a valid `IAudioMeterInformation` interface pointer.
            let peak = unsafe { meter.GetPeakValue() }.unwrap_or(0.0);
            if peak <= 0.002 {
                continue;
            }
        }
        if !process_exe_name(pid).is_some_and(|exe| is_ignored_exe(&exe, ignored))
            && !own_name.is_some_and(|name| was_started_by(pid, name, &running_processes()))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasapi_loopback_capture_starts_polls_and_shuts_down_cleanly() {
        let mut cap = WasapiLoopbackCapture::start();
        thread::sleep(Duration::from_millis(60));
        let snap = cap.snapshot();
        assert!(snap.peak.is_finite());
        assert!(snap.peak >= 0.0);
        cap.stop();
    }

    #[test]
    fn sound_from_a_workers_own_browser_is_not_another_app() {
        let processes = [
            (10, 1, "frame-rust.exe".to_string()),
            (20, 10, "frame-tools.exe".to_string()),
            (30, 20, "msedgewebview2.exe".to_string()),
            (31, 30, "msedgewebview2.exe".to_string()),
            (40, 1, "msedgewebview2.exe".to_string()),
        ];
        assert!(was_started_by(31, "Frame-Tools.exe", &processes));
        assert!(!was_started_by(40, "frame-tools.exe", &processes));
        assert!(!was_started_by(99, "frame-tools.exe", &processes));
        // The snapshot of this machine links a process to the one that started it.
        let me = std::process::id();
        let all = running_processes();
        let parent = all.iter().find(|(id, _, _)| *id == me).map(|(_, p, _)| *p);
        let parent_name = all
            .iter()
            .find(|(id, _, _)| Some(*id) == parent)
            .map(|p| &p.2);
        assert!(parent_name.is_none_or(|name| was_started_by(me, name, &all)));
    }

    #[test]
    fn ignored_executables_match_by_name() {
        let own = process_exe_name(std::process::id()).expect("own process is queryable");
        assert!(own.to_ascii_lowercase().ends_with(".exe"), "{own}");
        assert!(is_ignored_exe(&own, &[own.to_ascii_uppercase()]));
        assert!(!is_ignored_exe("vlc.exe", &["signalrgb.exe".to_string()]));
    }

    #[test]
    fn other_audio_monitor_starts_polls_and_shuts_down_cleanly() {
        let mut mon = OtherAudioMonitor::start();
        thread::sleep(Duration::from_millis(60));
        let _ = mon.is_other_app_playing();
        mon.stop();
    }

    #[test]
    fn decodes_24bit_and_32bit_pcm_loopback_buffers_to_stereo_f32() {
        // 1 frame stereo 24-bit packed PCM: L = +0x400000 (+0.5), R = -0x400000 (-0.5).
        let pcm24: [u8; 6] = [0x00, 0x00, 0x40, 0x00, 0x00, 0xC0];
        let mut out = Vec::new();
        // SAFETY: `pcm24` contains exactly 1 frame * 2 channels * 3 bytes = 6 valid bytes.
        unsafe {
            decode_to_stereo_f32(pcm24.as_ptr(), 1, 2, SampleEncoding::Int24Packed, &mut out);
        }
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-4, "L={}", out[0]);
        assert!((out[1] + 0.5).abs() < 1e-4, "R={}", out[1]);

        // 1 frame stereo 32-bit PCM: L = +0x4000_0000 (+0.5), R = -0x4000_0000 (-0.5).
        let mut pcm32 = Vec::new();
        pcm32.extend_from_slice(&(0x4000_0000_i32).to_le_bytes());
        pcm32.extend_from_slice(&(-0x4000_0000_i32).to_le_bytes());
        out.clear();
        // SAFETY: `pcm32` contains exactly 1 frame * 2 channels * 4 bytes = 8 valid bytes.
        unsafe {
            decode_to_stereo_f32(pcm32.as_ptr(), 1, 2, SampleEncoding::Int32, &mut out);
        }
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-4, "L={}", out[0]);
        assert!((out[1] + 0.5).abs() < 1e-4, "R={}", out[1]);
    }
}
