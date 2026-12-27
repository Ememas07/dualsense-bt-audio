//! Windows WASAPI loopback audio device enumeration and real-time capture.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE,
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::core::{GUID, PCWSTR};

/// `PKEY_Device_FriendlyName`.
pub(crate) const PKEY_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};
pub(crate) const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
pub(crate) const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
pub(crate) const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Lists all active Windows audio render endpoints.
pub fn list_render_devices() -> Vec<AudioDeviceInfo> {
    let mut out = Vec::new();
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let uninit = com_hr.is_ok();

    let result = unsafe {
        (|| -> windows::core::Result<Vec<AudioDeviceInfo>> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let default_id = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .ok()
                .and_then(|d| device_id(&d));
            let collection = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let count = collection.GetCount()?;
            let mut list = Vec::with_capacity(count as usize);
            for i in 0..count {
                let Ok(device) = collection.Item(i) else {
                    continue;
                };
                let Some(id) = device_id(&device) else {
                    continue;
                };
                let name = device_name(&device).unwrap_or_else(|| id.clone());
                let is_default = default_id.as_deref() == Some(id.as_str());
                list.push(AudioDeviceInfo {
                    id,
                    name,
                    is_default,
                });
            }
            list.sort_by(|a, b| b.is_default.cmp(&a.is_default).then_with(|| a.name.cmp(&b.name)));
            Ok(list)
        })()
    };

    if let Ok(list) = result {
        out = list;
    }
    if uninit {
        unsafe { CoUninitialize() };
    }
    out
}

pub(crate) unsafe fn device_id(device: &IMMDevice) -> Option<String> {
    let pwstr = unsafe { device.GetId().ok()? };
    if pwstr.is_null() {
        return None;
    }
    let s = unsafe { pwstr.to_string().ok() };
    unsafe { CoTaskMemFree(Some(pwstr.0.cast())) };
    s
}

pub(crate) unsafe fn device_name(device: &IMMDevice) -> Option<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ).ok()? };
    let mut val = unsafe { store.GetValue(&PKEY_FRIENDLY_NAME).ok()? };
    let inner = unsafe { &val.Anonymous.Anonymous };
    let name = if inner.vt == VT_LPWSTR && !unsafe { inner.Anonymous.pwszVal }.is_null() {
        unsafe { inner.Anonymous.pwszVal.to_string().ok() }
    } else {
        None
    };
    let _ = unsafe { PropVariantClear(&mut val) };
    name
}

struct Ring {
    data: VecDeque<[f32; 2]>,
    cap: usize,
}

impl Ring {
    fn new(cap: usize) -> Self {
        Self {
            data: VecDeque::with_capacity(cap),
            cap,
        }
    }

    fn push_frame(&mut self, frame: [f32; 2]) {
        if self.data.len() >= self.cap {
            self.data.pop_front();
        }
        self.data.push_back(frame);
    }

    fn drain_into(&mut self, out: &mut Vec<[f32; 2]>) {
        out.clear();
        out.extend(self.data.drain(..));
    }

    fn clear(&mut self) {
        self.data.clear();
    }
}

/// Active WASAPI loopback capture stream.
pub struct LoopbackCapture {
    stop: Arc<AtomicBool>,
    ring: Arc<Mutex<Ring>>,
    sample_rate: Arc<AtomicU32>,
    channels: Arc<AtomicU16>,
    active_name: Arc<Mutex<String>>,
    last_error: Arc<Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl LoopbackCapture {
    pub fn start(target_device_id: Option<String>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let ring = Arc::new(Mutex::new(Ring::new(48_000 / 5))); // ~200 ms max
        let sample_rate = Arc::new(AtomicU32::new(48_000));
        let channels = Arc::new(AtomicU16::new(2));
        let active_name = Arc::new(Mutex::new(String::new()));
        let last_error = Arc::new(Mutex::new(None));

        let t_stop = Arc::clone(&stop);
        let t_ring = Arc::clone(&ring);
        let t_sr = Arc::clone(&sample_rate);
        let t_ch = Arc::clone(&channels);
        let t_name = Arc::clone(&active_name);
        let t_err = Arc::clone(&last_error);

        let thread = std::thread::Builder::new()
            .name("wasapi-loopback".into())
            .spawn(move || {
                capture_thread(target_device_id, t_stop, t_ring, t_sr, t_ch, t_name, t_err);
            })
            .ok();

        Self {
            stop,
            ring,
            sample_rate,
            channels,
            active_name,
            last_error,
            thread,
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Acquire)
    }

    pub fn channels(&self) -> u16 {
        self.channels.load(Ordering::Acquire)
    }

    pub fn active_name(&self) -> String {
        self.active_name
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn drain_frames(&self, out: &mut Vec<[f32; 2]>) {
        let mut r = self.ring.lock().unwrap_or_else(PoisonError::into_inner);
        r.drain_into(out);
    }
}

impl Drop for LoopbackCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn capture_thread(
    target_id: Option<String>,
    stop: Arc<AtomicBool>,
    ring: Arc<Mutex<Ring>>,
    sample_rate: Arc<AtomicU32>,
    channels: Arc<AtomicU16>,
    active_name: Arc<Mutex<String>>,
    last_error: Arc<Mutex<Option<String>>>,
) {
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let uninit = com_hr.is_ok();

    while !stop.load(Ordering::Acquire) {
        let res = unsafe {
            run_capture_session(
                target_id.as_deref(),
                &stop,
                &ring,
                &sample_rate,
                &channels,
                &active_name,
                &last_error,
            )
        };
        if let Err(err) = res
            && !stop.load(Ordering::Acquire)
        {
            *last_error.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(format!("Capture error: {err}"));
            ring.lock().unwrap_or_else(PoisonError::into_inner).clear();
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    if uninit {
        unsafe { CoUninitialize() };
    }
}

unsafe fn run_capture_session(
    target_id: Option<&str>,
    stop: &AtomicBool,
    ring: &Mutex<Ring>,
    sample_rate: &AtomicU32,
    channels_out: &AtomicU16,
    active_name: &Mutex<String>,
    last_error: &Mutex<Option<String>>,
) -> windows::core::Result<()> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let device: IMMDevice = match target_id {
        Some(id) if !id.is_empty() => {
            let wide: Vec<u16> = id.encode_utf16().chain([0]).collect();
            unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr()))? }
        }
        _ => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole)? },
    };

    let name = unsafe { device_name(&device) }.unwrap_or_else(|| "Unknown Audio Device".into());
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
    let fmt_ptr = unsafe { client.GetMixFormat()? };
    if fmt_ptr.is_null() {
        return Ok(());
    }
    let fmt = unsafe { *fmt_ptr };
    let is_float = fmt.wFormatTag == WAVE_FORMAT_IEEE_FLOAT
        || (fmt.wFormatTag == WAVE_FORMAT_EXTENSIBLE && fmt.cbSize >= 22 && unsafe {
            let sub = fmt_ptr.cast::<u8>().add(24).cast::<GUID>().read_unaligned();
            sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        });
    let ch = usize::from(fmt.nChannels.max(1));
    let sr = fmt.nSamplesPerSec;
    let bits = fmt.wBitsPerSample;

    let init_res = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            300_000, // 30 ms shared buffer
            0,
            fmt_ptr,
            None,
        )
    };
    unsafe { CoTaskMemFree(Some(fmt_ptr.cast())) };
    init_res?;

    if !(is_float && bits == 32 || !is_float && bits == 16) {
        *last_error.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(format!("Unsupported device mix format: {bits}-bit (float={is_float})"));
        return Ok(());
    }

    let capture: IAudioCaptureClient = unsafe { client.GetService()? };
    sample_rate.store(sr, Ordering::Release);
    channels_out.store(ch as u16, Ordering::Release);
    *active_name.lock().unwrap_or_else(PoisonError::into_inner) = name;
    *last_error.lock().unwrap_or_else(PoisonError::into_inner) = None;

    unsafe { client.Start()? };

    while !stop.load(Ordering::Acquire) {
        let mut packet_frames = unsafe { capture.GetNextPacketSize()? };
        if packet_frames == 0 {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        while packet_frames > 0 && !stop.load(Ordering::Acquire) {
            let mut data_ptr = std::ptr::null_mut();
            let mut num_frames = 0u32;
            let mut flags = 0u32;
            unsafe { capture.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)? };

            let frames_n = num_frames as usize;
            if frames_n > 0 {
                let mut r = ring.lock().unwrap_or_else(PoisonError::into_inner);
                if (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || data_ptr.is_null() {
                    for _ in 0..frames_n {
                        r.push_frame([0.0, 0.0]);
                    }
                } else if is_float {
                    let samples = unsafe {
                        std::slice::from_raw_parts(data_ptr.cast::<f32>(), frames_n * ch)
                    };
                    for chunk in samples.chunks_exact(ch) {
                        let l = chunk[0];
                        let rr = if ch >= 2 { chunk[1] } else { l };
                        r.push_frame([l, rr]);
                    }
                } else {
                    let samples = unsafe {
                        std::slice::from_raw_parts(data_ptr.cast::<i16>(), frames_n * ch)
                    };
                    for chunk in samples.chunks_exact(ch) {
                        let l = f32::from(chunk[0]) / 32768.0;
                        let rr = if ch >= 2 {
                            f32::from(chunk[1]) / 32768.0
                        } else {
                            l
                        };
                        r.push_frame([l, rr]);
                    }
                }
            }

            unsafe { capture.ReleaseBuffer(num_frames)? };
            packet_frames = unsafe { capture.GetNextPacketSize()? };
        }
    }

    let _ = unsafe { client.Stop() };
    Ok(())
}
