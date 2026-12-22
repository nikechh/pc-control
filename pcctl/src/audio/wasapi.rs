//! The real `AudioIo`: COM + WASAPI. This is the only file with `unsafe` code
//! for audio (PLAN-audio-mirror.md, 5A).
//!
//!   IMMDeviceEnumerator ─► IMMDevice (source) ─► IAudioClient (loopback) ─► IAudioCaptureClient
//!          │                                                                  │ packets
//!          │                                                                  ▼
//!          │                                                           Pump (drift.rs)
//!          │                                                                  │
//!          └─────────► IMMDevice (target) ─► IAudioClient (event, autoconvert) ─► IAudioRenderClient
//!
//! Also here: the source's peak meter (Idle mode), the single-instance mutex (4A),
//! the stop event and the per-user autostart entry (T10), the log timestamp,
//! the Ctrl+C handler, MMCSS registration, and two helpers for the hardware tests.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::core::{Interface, GUID, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE,
};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    eConsole, eRender, AudioSessionStateActive, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
    IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator, AUDCLNT_SHAREMODE_EXCLUSIVE,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegDeleteKeyW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, CreateMutexW, OpenEventW, OpenMutexW,
    GetCurrentProcess, SetEvent, SetProcessWorkingSetSize, WaitForSingleObject, EVENT_MODIFY_STATE,
    SYNCHRONIZATION_SYNCHRONIZE,
};

use super::drift::Pump;
use super::{AudioIo, Endpoint, IoError, Side, StreamInfo};

/// 100-ns units.
const CAPTURE_BUFFER: i64 = 1_000_000; // 100 ms
const RENDER_BUFFER: i64 = 200_000; // 20 ms
/// Upper bound on packets drained per wakeup, so a misbehaving driver can't
/// keep the loop spinning.
const MAX_PACKETS_PER_READ: u32 = 64;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

fn io_err(op: &'static str, side: Side) -> impl Fn(windows::core::Error) -> IoError {
    move |e| IoError { code: e.code().0, op, side, message: e.message() }
}

/// Copy a COM-allocated wide string and free it.
unsafe fn take_pwstr(p: PWSTR) -> String {
    let s = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const _));
    s
}

/// A copy of a WAVEFORMATEX(+extension) as bytes; WAVEFORMATEX is packed, so a
/// byte buffer is correctly aligned for it.
struct Format(Vec<u8>);

impl Format {
    /// Copies the format returned by GetMixFormat and frees the original.
    unsafe fn take(p: *mut WAVEFORMATEX) -> Self {
        let head = std::ptr::read_unaligned(p);
        let len = std::mem::size_of::<WAVEFORMATEX>() + head.cbSize as usize;
        let bytes = std::slice::from_raw_parts(p as *const u8, len).to_vec();
        CoTaskMemFree(Some(p as *const _));
        Self(bytes)
    }

    /// Plain integer PCM, for the exclusive-mode test stream (exit review 12A).
    fn pcm16(rate: u32, channels: u16) -> Self {
        let block = channels * 2;
        let f = WAVEFORMATEX {
            wFormatTag: 1, // WAVE_FORMAT_PCM
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * block as u32,
            nBlockAlign: block,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(&f as *const WAVEFORMATEX as *const u8, std::mem::size_of::<WAVEFORMATEX>())
        };
        Self(bytes.to_vec())
    }

    fn header(&self) -> WAVEFORMATEX {
        unsafe { std::ptr::read_unaligned(self.0.as_ptr() as *const WAVEFORMATEX) }
    }

    fn as_ptr(&self) -> *const WAVEFORMATEX {
        self.0.as_ptr() as *const WAVEFORMATEX
    }

    fn is_float(&self) -> bool {
        let h = self.header();
        let tag = h.wFormatTag;
        if tag == WAVE_FORMAT_IEEE_FLOAT {
            return true;
        }
        if tag == WAVE_FORMAT_EXTENSIBLE && self.0.len() >= std::mem::size_of::<WAVEFORMATEXTENSIBLE>() {
            let ext = unsafe { std::ptr::read_unaligned(self.0.as_ptr() as *const WAVEFORMATEXTENSIBLE) };
            let sub = ext.SubFormat;
            return sub == SUBTYPE_IEEE_FLOAT;
        }
        false
    }

    fn describe(&self) -> String {
        let h = self.header();
        let (rate, channels, bits) = (h.nSamplesPerSec, h.nChannels, h.wBitsPerSample);
        let kind = if self.is_float() { "float" } else { "PCM" };
        format!("{rate} Hz, {channels} ch, {bits}-bit {kind}")
    }
}

struct Streams {
    capture_client: IAudioClient,
    capture: IAudioCaptureClient,
    render_client: IAudioClient,
    render: IAudioRenderClient,
    frame_bytes: usize,
    buffer_frames: u32,
}

impl Drop for Streams {
    fn drop(&mut self) {
        unsafe {
            let _ = self.capture_client.Stop();
            let _ = self.render_client.Stop();
        }
    }
}

/// Holds COM initialized for this thread (MTA) for as long as it lives.
struct ComGuard;

impl ComGuard {
    fn new() -> Result<Self, IoError> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().map_err(io_err("CoInitializeEx", Side::Neither))?;
        Ok(Self)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// The real audio system. Not `Send`: create it on the thread that uses it.
pub struct Wasapi {
    start: Instant,
    enumerator: Option<IMMDeviceEnumerator>,
    streams: Option<Streams>,
    meter: Option<(String, IAudioMeterInformation)>,
    event: HANDLE,
    mmcss: Option<HANDLE>,
    // Last: COM must outlive every interface above (fields drop in order).
    _com: ComGuard,
}

impl Wasapi {
    pub fn new() -> Result<Self, IoError> {
        let com = ComGuard::new()?;
        let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.map_err(io_err("CreateEventW", Side::Neither))?;
        Ok(Self { start: Instant::now(), enumerator: None, streams: None, meter: None, event, mmcss: None, _com: com })
    }

    /// Ask MMCSS to schedule this thread as "Pro Audio", so the mirror isn't
    /// starved while a game loads the CPU. Best effort.
    pub fn boost_thread(&mut self) {
        if self.mmcss.is_none() {
            let mut index = 0u32;
            self.mmcss = unsafe { AvSetMmThreadCharacteristicsW(windows::core::w!("Pro Audio"), &mut index) }.ok();
        }
    }

    fn enumerator(&mut self) -> Result<&IMMDeviceEnumerator, IoError> {
        if self.enumerator.is_none() {
            let e: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(io_err("create the device enumerator", Side::Neither))?;
            self.enumerator = Some(e);
        }
        Ok(self.enumerator.as_ref().expect("just set"))
    }

    fn device(&mut self, id: &str, side: Side) -> Result<IMMDevice, IoError> {
        let id = HSTRING::from(id);
        let e = self.enumerator()?;
        unsafe { e.GetDevice(&id) }.map_err(io_err("find the device", side))
    }

    /// An audio client on `id` plus that device's shared-mode mix format: the
    /// first step of every stream (exit review 5A).
    fn activate(&mut self, id: &str, side: Side) -> Result<(IAudioClient, Format), IoError> {
        let device = self.device(id, side)?;
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(io_err("activate the device", side))?;
            let format = Format::take(client.GetMixFormat().map_err(io_err("read the mix format", side))?);
            Ok((client, format))
        }
    }

    /// A device's mix format, e.g. "48000 Hz, 2 ch, 32-bit float".
    pub fn mix_format(&mut self, id: &str) -> Result<String, IoError> {
        Ok(self.activate(id, Side::Neither)?.1.describe())
    }

    /// Play a sine tone on `device` until `duration` has passed. Shared mode in
    /// the device's float mix format; with `exclusive`, exclusive mode in 48 kHz
    /// 16-bit stereo PCM instead. Hardware tests only (10A, exit review 12A).
    #[doc(hidden)]
    pub fn play_tone(&mut self, device: &str, hz: f32, amplitude: f32, duration: Duration, exclusive: bool) -> Result<(), IoError> {
        let side = Side::Source;
        let (client, mix) = self.activate(device, side)?;
        let format = if exclusive { Format::pcm16(48_000, 2) } else { mix };
        assert!(exclusive || format.is_float(), "tone test needs a float mix format, got {}", format.describe());
        let h = format.header();
        let (rate, channels) = (h.nSamplesPerSec as f32, h.nChannels as usize);
        let mode = if exclusive { AUDCLNT_SHAREMODE_EXCLUSIVE } else { AUDCLNT_SHAREMODE_SHARED };
        unsafe {
            client.Initialize(mode, 0, CAPTURE_BUFFER, 0, format.as_ptr(), None).map_err(io_err("Initialize (tone)", side))?;
            let render: IAudioRenderClient = client.GetService().map_err(io_err("GetService (tone)", side))?;
            let size = client.GetBufferSize().map_err(io_err("GetBufferSize (tone)", side))?;
            client.Start().map_err(io_err("Start (tone)", side))?;
            let start = Instant::now();
            let mut n = 0u64;
            while start.elapsed() < duration {
                let free = size - client.GetCurrentPadding().map_err(io_err("GetCurrentPadding (tone)", side))?;
                if free > 0 {
                    let p = render.GetBuffer(free).map_err(io_err("GetBuffer (tone)", side))?;
                    let frames = free as usize;
                    for i in 0..frames {
                        let v = amplitude * (2.0 * std::f32::consts::PI * hz * n as f32 / rate).sin();
                        for c in 0..channels {
                            if exclusive {
                                *(p as *mut i16).add(i * channels + c) = (v * i16::MAX as f32) as i16;
                            } else {
                                *(p as *mut f32).add(i * channels + c) = v;
                            }
                        }
                        n += 1;
                    }
                    render.ReleaseBuffer(free, 0).map_err(io_err("ReleaseBuffer (tone)", side))?;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = client.Stop();
        }
        Ok(())
    }

    /// Record `duration` of what plays on `device` (loopback). Returns channel 0
    /// samples and the sample rate. Used by the hardware round-trip test (10A).
    #[doc(hidden)]
    pub fn record_loopback(&mut self, device: &str, duration: Duration) -> Result<(Vec<f32>, u32), IoError> {
        let side = Side::Target;
        let (client, format) = self.activate(device, side)?;
        assert!(format.is_float(), "loopback test needs a float mix format, got {}", format.describe());
        let h = format.header();
        let channels = h.nChannels as usize;
        unsafe {
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, CAPTURE_BUFFER, 0, format.as_ptr(), None)
                .map_err(io_err("Initialize (record)", side))?;
            let capture: IAudioCaptureClient = client.GetService().map_err(io_err("GetService (record)", side))?;
            client.Start().map_err(io_err("Start (record)", side))?;
            let mut samples = Vec::new();
            let start = Instant::now();
            while start.elapsed() < duration {
                while capture.GetNextPacketSize().map_err(io_err("GetNextPacketSize (record)", side))? > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                    capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None).map_err(io_err("GetBuffer (record)", side))?;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        samples.extend(std::iter::repeat_n(0.0, frames as usize));
                    } else {
                        let all = std::slice::from_raw_parts(data as *const f32, frames as usize * channels);
                        samples.extend(all.chunks(channels).map(|f| f[0]));
                    }
                    capture.ReleaseBuffer(frames).map_err(io_err("ReleaseBuffer (record)", side))?;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = client.Stop();
            Ok((samples, h.nSamplesPerSec))
        }
    }

    /// Whether process `pid` has an *active* audio session (a running stream) on
    /// `device`. Active streams are what block automatic sleep, and reading
    /// sessions needs no admin rights, unlike `powercfg /requests` (exit review 11A).
    #[doc(hidden)]
    pub fn session_active(&mut self, device: &str, pid: u32) -> Result<bool, IoError> {
        let side = Side::Target;
        let device = self.device(device, side)?;
        unsafe {
            let manager: IAudioSessionManager2 =
                device.Activate(CLSCTX_ALL, None).map_err(io_err("open the session manager", side))?;
            let sessions = manager.GetSessionEnumerator().map_err(io_err("list sessions", side))?;
            for i in 0..sessions.GetCount().map_err(io_err("count sessions", side))? {
                let control = sessions.GetSession(i).map_err(io_err("read a session", side))?;
                let control: IAudioSessionControl2 = control.cast().map_err(io_err("read a session", side))?;
                if control.GetProcessId().unwrap_or(0) == pid
                    && control.GetState().map_err(io_err("read a session state", side))? == AudioSessionStateActive
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// Give unused pages back to Windows when the mirror goes idle (exit review 14A):
/// the audio DLLs' pages are only needed again when sound resumes, and they come
/// back as cheap soft faults then. Best effort.
pub fn trim_working_set() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

impl Drop for Wasapi {
    fn drop(&mut self) {
        self.streams = None;
        self.meter = None;
        self.enumerator = None;
        unsafe {
            if let Some(h) = self.mmcss.take() {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
            let _ = CloseHandle(self.event);
        }
    }
}

impl AudioIo for Wasapi {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn endpoints(&mut self) -> Result<Vec<Endpoint>, IoError> {
        let side = Side::Neither;
        let e = self.enumerator()?;
        unsafe {
            let all = e.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).map_err(io_err("list output devices", side))?;
            let count = all.GetCount().map_err(io_err("count output devices", side))?;
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count {
                let device = all.Item(i).map_err(io_err("read an output device", side))?;
                let id = take_pwstr(device.GetId().map_err(io_err("read a device id", side))?);
                let store = device.OpenPropertyStore(STGM_READ).map_err(io_err("open device properties", side))?;
                let mut value = store.GetValue(&PKEY_Device_FriendlyName).map_err(io_err("read a device name", side))?;
                let name = match PropVariantToStringAlloc(&value) {
                    Ok(p) => take_pwstr(p),
                    Err(_) => id.clone(),
                };
                let _ = PropVariantClear(&mut value);
                out.push(Endpoint { id, name });
            }
            Ok(out)
        }
    }

    fn default_id(&mut self) -> Result<String, IoError> {
        let e = self.enumerator()?;
        unsafe {
            let device = e.GetDefaultAudioEndpoint(eRender, eConsole).map_err(io_err("find the default output", Side::Source))?;
            Ok(take_pwstr(device.GetId().map_err(io_err("read the default output's id", Side::Source))?))
        }
    }

    fn open(&mut self, source: &str, target: &str) -> Result<StreamInfo, IoError> {
        self.close();
        let (s, t) = (Side::Source, Side::Target);
        let (capture_client, format) = self.activate(source, s)?;
        // The target's own mix format doesn't matter: AUTOCONVERTPCM adapts ours.
        let (render_client, _) = self.activate(target, t)?;
        unsafe {
            capture_client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, CAPTURE_BUFFER, 0, format.as_ptr(), None)
                .map_err(io_err("IAudioClient::Initialize (loopback)", s))?;
            let capture: IAudioCaptureClient = capture_client.GetService().map_err(io_err("get the capture client", s))?;

            let flags =
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            render_client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, RENDER_BUFFER, 0, format.as_ptr(), None)
                .map_err(io_err("IAudioClient::Initialize (render)", t))?;
            render_client.SetEventHandle(self.event).map_err(io_err("set the render event", t))?;
            let buffer_frames = render_client.GetBufferSize().map_err(io_err("read the render buffer size", t))?;
            let render: IAudioRenderClient = render_client.GetService().map_err(io_err("get the render client", t))?;

            // Start the target with a buffer of silence so it doesn't underrun at once.
            render.GetBuffer(buffer_frames).map_err(io_err("prefill the render buffer", t))?;
            render
                .ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                .map_err(io_err("prefill the render buffer", t))?;

            let frame_bytes = format.header().nBlockAlign as usize;
            let rate = format.header().nSamplesPerSec;
            let streams = Streams { capture_client, capture, render_client, render, frame_bytes, buffer_frames };
            streams.capture_client.Start().map_err(io_err("start the loopback capture", s))?;
            streams.render_client.Start().map_err(io_err("start the render stream", t))?;
            self.streams = Some(streams);
            Ok(StreamInfo { frame_bytes, rate, format: format.describe() })
        }
    }

    fn close(&mut self) {
        self.streams = None;
    }

    fn reset(&mut self) {
        self.streams = None;
        self.meter = None;
        self.enumerator = None;
    }

    fn wait(&mut self, timeout: Duration) -> Result<(), IoError> {
        if self.streams.is_some() {
            unsafe { WaitForSingleObject(self.event, timeout.as_millis() as u32) };
        } else {
            std::thread::sleep(timeout);
        }
        Ok(())
    }

    fn read_into(&mut self, pump: &mut Pump) -> Result<(u32, u32), IoError> {
        let s = self.streams.as_ref().expect("read_into without open streams");
        let side = Side::Source;
        let (mut packets, mut audible) = (0, 0);
        unsafe {
            while packets < MAX_PACKETS_PER_READ && s.capture.GetNextPacketSize().map_err(io_err("read the loopback", side))? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                s.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None).map_err(io_err("read a loopback packet", side))?;
                pump.note_packet(flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0);
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    // The data pointer must not be read for silent packets (7A).
                    pump.push_silence(frames as usize);
                } else if pump.push(std::slice::from_raw_parts(data, frames as usize * s.frame_bytes)) {
                    audible += 1;
                }
                s.capture.ReleaseBuffer(frames).map_err(io_err("release a loopback packet", side))?;
                packets += 1;
            }
        }
        Ok((packets, audible))
    }

    fn write_from(&mut self, pump: &mut Pump) -> Result<u32, IoError> {
        let s = self.streams.as_ref().expect("write_from without open streams");
        let side = Side::Target;
        unsafe {
            let padding = s.render_client.GetCurrentPadding().map_err(io_err("read the render padding", side))?;
            let free = s.buffer_frames.saturating_sub(padding);
            if free == 0 {
                return Ok(0);
            }
            let p = s.render.GetBuffer(free).map_err(io_err("get the render buffer", side))?;
            pump.render(std::slice::from_raw_parts_mut(p, free as usize * s.frame_bytes));
            s.render.ReleaseBuffer(free, 0).map_err(io_err("release the render buffer", side))?;
            Ok(free)
        }
    }

    fn peak(&mut self, device: &str) -> Result<f32, IoError> {
        if self.meter.as_ref().is_none_or(|(id, _)| id != device) {
            let d = self.device(device, Side::Source)?;
            let meter: IAudioMeterInformation =
                unsafe { d.Activate(CLSCTX_ALL, None) }.map_err(io_err("open the peak meter", Side::Source))?;
            self.meter = Some((device.to_string(), meter));
        }
        let (_, meter) = self.meter.as_ref().expect("just set");
        unsafe { meter.GetPeakValue() }.map_err(io_err("read the peak meter", Side::Source))
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
static STOPPED: AtomicBool = AtomicBool::new(false);

const CTRL_CLOSE_EVENT: u32 = 2;
const CTRL_LOGOFF_EVENT: u32 = 5;
const CTRL_SHUTDOWN_EVENT: u32 = 6;

/// Runs on a thread Windows creates. For Ctrl+C / Ctrl+Break, returning ends
/// nothing. For console close, sign-out and shutdown, Windows ends the process
/// as soon as this returns, so wait (up to 2 s) until the mirror has released
/// its streams and logged "stopped" (exit review 3A).
unsafe extern "system" fn on_console_ctrl(kind: u32) -> windows::core::BOOL {
    STOP.store(true, Ordering::SeqCst);
    if matches!(kind, CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT) {
        let start = Instant::now();
        while !STOPPED.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    true.into()
}

/// Called once the mirror has stopped and said so; releases a waiting handler.
pub fn mark_stopped() {
    STOPPED.store(true, Ordering::SeqCst);
}

/// Route Ctrl+C, Ctrl+Break, closing the console, sign-out and shutdown to a stop flag.
pub fn install_stop_handler() -> Result<&'static AtomicBool, IoError> {
    unsafe { SetConsoleCtrlHandler(Some(on_console_ctrl), true) }.map_err(io_err("SetConsoleCtrlHandler", Side::Neither))?;
    Ok(&STOP)
}

pub const MIRROR_MUTEX: &str = "Local\\pcctl-audio-mirror";

/// Held while a mirror runs (4A). Dropping it releases the name.
pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// `Ok(None)` if another process (or guard) already holds `name`.
pub fn single_instance(name: &str) -> Result<Option<InstanceGuard>, IoError> {
    let wide = HSTRING::from(name);
    unsafe {
        let handle =
            CreateMutexW(None, false, &wide).map_err(io_err("CreateMutexW", Side::Neither))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            return Ok(None);
        }
        Ok(Some(InstanceGuard(handle)))
    }
}

/// Whether some process holds `name`. Only looks: taking the name to find out could
/// make a mirror that's just starting think another copy is running.
pub fn instance_exists(name: &str) -> Result<bool, IoError> {
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &HSTRING::from(name)) } {
        Ok(handle) => {
            unsafe { CloseHandle(handle) }.ok();
            Ok(true)
        }
        Err(e) if e.code().0 == super::hr::FILE_NOT_FOUND => Ok(false),
        Err(e) => Err(IoError::new(e.code().0, "check for a running mirror", Side::Neither)),
    }
}

/// Named event that `pcctl audio stop` signals, so a mirror running without a
/// window (autostart, T10) can exit cleanly. Same session only (`Local\`).
pub const STOP_EVENT: &str = "Local\\pcctl-audio-mirror-stop";

/// Create the stop event and set `flag` when it's signalled. The waiting thread
/// sleeps in the kernel until then, so it costs nothing while the mirror runs.
pub fn watch_stop_event(name: &str, flag: &'static AtomicBool) -> Result<(), IoError> {
    let wide = HSTRING::from(name);
    let event = unsafe { CreateEventW(None, true, false, &wide) }
        .map_err(io_err("CreateEventW (stop)", Side::Neither))?;
    // HANDLE isn't Send; pass the raw value to the thread that owns it from here on.
    let raw = event.0 as usize;
    std::thread::Builder::new()
        .name("stop-event".into())
        .stack_size(64 * 1024)
        .spawn(move || unsafe {
            let event = HANDLE(raw as *mut _);
            WaitForSingleObject(event, u32::MAX);
            flag.store(true, Ordering::SeqCst);
            let _ = CloseHandle(event);
        })
        .map_err(|e| IoError { code: 0, op: "start the stop-event thread", side: Side::Neither, message: e.to_string() })?;
    Ok(())
}

/// Signal a running mirror to stop. `Ok(false)` if none is running.
pub fn request_stop(name: &str) -> Result<bool, IoError> {
    let wide = HSTRING::from(name);
    unsafe {
        let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, &wide) else {
            return Ok(false);
        };
        let result = SetEvent(event).map_err(io_err("SetEvent (stop)", Side::Neither));
        let _ = CloseHandle(event);
        result.map(|()| true)
    }
}

/// A string value under HKCU. Tests pass a scratch key instead of the real Run
/// key, so they can never leave a stray autostart entry behind (exit review 7A).
pub struct RegValue<'a> {
    pub key: &'a str,
    pub name: &'a str,
}

/// Per-user autostart entry (T10): `HKCU\…\Run`, so no admin rights are needed
/// (S6) and it shows in Settings → Apps → Startup, where it can be turned off.
pub const AUTOSTART: RegValue<'static> =
    RegValue { key: r"Software\Microsoft\Windows\CurrentVersion\Run", name: "pc-control audio mirror" };

fn reg_err(op: &'static str, code: windows::Win32::Foundation::WIN32_ERROR) -> IoError {
    let hr = code.to_hresult();
    IoError { code: hr.0, op, side: Side::Neither, message: hr.message() }
}

/// The value's text, or `None` if it isn't set.
pub fn reg_get(at: &RegValue) -> Result<Option<String>, IoError> {
    let (key, value) = (HSTRING::from(at.key), HSTRING::from(at.name));
    let mut buf = vec![0u16; 2048];
    let mut bytes = (buf.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, &key, &value, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut bytes))
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(reg_err("read the autostart entry", status));
    }
    let len = (bytes as usize / 2).saturating_sub(1); // drop the terminating NUL
    Ok(Some(String::from_utf16_lossy(&buf[..len])))
}

pub fn reg_set(at: &RegValue, text: &str) -> Result<(), IoError> {
    let (key, value) = (HSTRING::from(at.key), HSTRING::from(at.name));
    let data: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let status = unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, &key, &value, REG_SZ.0, Some(data.as_ptr() as *const _), (data.len() * 2) as u32)
    };
    if status != ERROR_SUCCESS {
        return Err(reg_err("write the autostart entry", status));
    }
    Ok(())
}

/// `Ok(false)` if there was no value.
pub fn reg_remove(at: &RegValue) -> Result<bool, IoError> {
    let (key, value) = (HSTRING::from(at.key), HSTRING::from(at.name));
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &key, &value) } {
        ERROR_SUCCESS => Ok(true),
        ERROR_FILE_NOT_FOUND => Ok(false),
        other => Err(reg_err("remove the autostart entry", other)),
    }
}

/// Delete a whole HKCU key (only empty or leaf keys); for test cleanup.
#[doc(hidden)]
pub fn reg_delete_key(key: &str) {
    let key = HSTRING::from(key);
    let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, &key) };
}

/// Local time as "YYYY-MM-DD HH:MM:SS", for the log file.
pub fn local_timestamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::hr;
    use windows::Win32::Media::Audio as A;

    #[test]
    fn hresult_table_matches_the_windows_crate() {
        assert_eq!(hr::AUDCLNT_E_DEVICE_INVALIDATED, A::AUDCLNT_E_DEVICE_INVALIDATED.0);
        assert_eq!(hr::AUDCLNT_E_DEVICE_IN_USE, A::AUDCLNT_E_DEVICE_IN_USE.0);
        assert_eq!(hr::AUDCLNT_E_ENDPOINT_CREATE_FAILED, A::AUDCLNT_E_ENDPOINT_CREATE_FAILED.0);
        assert_eq!(hr::AUDCLNT_E_SERVICE_NOT_RUNNING, A::AUDCLNT_E_SERVICE_NOT_RUNNING.0);
        assert_eq!(hr::AUDCLNT_E_RESOURCES_INVALIDATED, A::AUDCLNT_E_RESOURCES_INVALIDATED.0);
        assert_eq!(hr::AUDCLNT_E_UNSUPPORTED_FORMAT, A::AUDCLNT_E_UNSUPPORTED_FORMAT.0);
        use windows::Win32::Foundation as F;
        assert_eq!(hr::NOT_FOUND, F::ERROR_NOT_FOUND.to_hresult().0);
        assert_eq!(hr::FILE_NOT_FOUND, F::ERROR_FILE_NOT_FOUND.to_hresult().0);
        assert_eq!(hr::RPC_E_DISCONNECTED, F::RPC_E_DISCONNECTED.0);
        assert_eq!(hr::E_ACCESSDENIED, F::E_ACCESSDENIED.0);
    }

    #[test]
    fn a_second_instance_is_refused_until_the_first_is_dropped() {
        // A test-only name, so a real mirror running on this PC doesn't interfere (12A).
        let name = format!("Local\\pcctl-audio-mirror-test-{}", std::process::id());
        let first = single_instance(&name).unwrap().expect("first instance");
        assert!(single_instance(&name).unwrap().is_none(), "second instance must be refused");
        drop(first);
        assert!(single_instance(&name).unwrap().is_some(), "free again after the first exits");
    }

    #[test]
    fn stop_requests_reach_a_running_mirror_only() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let name = format!("Local\\pcctl-audio-mirror-stop-test-{}", std::process::id());
        assert!(!request_stop(&name).unwrap(), "no mirror yet: nothing to stop");
        watch_stop_event(&name, &FLAG).unwrap();
        assert!(!FLAG.load(Ordering::SeqCst));
        assert!(request_stop(&name).unwrap());
        let start = Instant::now();
        while !FLAG.load(Ordering::SeqCst) {
            assert!(start.elapsed() < Duration::from_secs(2), "stop flag never set");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn timestamps_are_sortable_local_time() {
        let t = local_timestamp();
        assert_eq!(t.len(), 19, "{t}");
        assert!(t.chars().enumerate().all(|(i, c)| match i {
            4 | 7 => c == '-',
            10 => c == ' ',
            13 | 16 => c == ':',
            _ => c.is_ascii_digit(),
        }), "{t}");
    }

    #[test]
    fn registry_values_round_trip_on_a_scratch_key() {
        // Never the real Run key (exit review 7A).
        let key = format!(r"Software\pc-control-test-{}", std::process::id());
        let at = RegValue { key: &key, name: "audio mirror" };
        assert_eq!(reg_get(&at).unwrap(), None);
        assert!(!reg_remove(&at).unwrap());
        let command = r#""C:\Windows\System32\conhost.exe" --headless "C:\Tools Ü\pcctl.exe" audio mirror --to "MAG""#;
        reg_set(&at, command).unwrap();
        assert_eq!(reg_get(&at).unwrap().as_deref(), Some(command));
        reg_set(&at, "shorter").unwrap();
        assert_eq!(reg_get(&at).unwrap().as_deref(), Some("shorter"));
        assert!(reg_remove(&at).unwrap());
        assert_eq!(reg_get(&at).unwrap(), None);
        reg_delete_key(&key);
    }
}
