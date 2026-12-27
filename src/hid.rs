//! Win32 HID transport for a Sony DualSense / DualSense Edge over USB or Bluetooth.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData,
    HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid, HidD_GetPreparsedData, HidP_GetCaps,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
};
use windows_sys::Win32::System::Threading::CreateEventW;

use crate::protocol::{
    ControllerStatus, DUALSENSE_EDGE_PID, DUALSENSE_PID, SONY_VID, Transport, parse_input_status,
};

const WRITE_TIMEOUT_MS: u32 = 100;
const READ_TIMEOUT_MS: u32 = 500;

struct SharedState {
    alive: AtomicBool,
    stop: AtomicBool,
    battery_percent: AtomicU8,
    charging: AtomicBool,
    headphones: AtomicBool,
}

/// Active DualSense HID connection (wired USB or Bluetooth) with serialized
/// writes and a background input-report reader for battery and jack status.
pub struct DualSenseDevice {
    handle: HANDLE,
    write_event: HANDLE,
    write_lock: Mutex<()>,
    state: Arc<SharedState>,
    reader: Option<JoinHandle<()>>,
    transport: Transport,
    model_name: String,
    input_len: usize,
    output_len: usize,
}

// SAFETY: `handle` and `write_event` are owned exclusively and writes are serialized via `write_lock`.
unsafe impl Send for DualSenseDevice {}

impl DualSenseDevice {
    /// Finds and opens an awake DualSense or DualSense Edge, preferring wired USB
    /// over Bluetooth when both are present.
    pub fn open_first() -> Option<Self> {
        let mut bt_candidate: Option<(HANDLE, u16, usize, usize, usize)> = None;

        for path in enumerate_hid_paths() {
            let lower = String::from_utf16_lossy(&path).to_ascii_lowercase();
            if !lower.contains("054c") {
                continue;
            }
            let Some((handle, pid, input_len, output_len, feature_len)) = open_hid(&path) else {
                continue;
            };
            let is_dualsense = pid == DUALSENSE_PID || pid == DUALSENSE_EDGE_PID;
            if !is_dualsense || output_len == 0 || feature_len == 0 {
                unsafe { CloseHandle(handle) };
                continue;
            }
            let is_bt = lower.contains("{00001124-") || input_len > 64;
            if is_bt {
                // Feature report 0x05 switches a BT controller to full 0x31 reports
                // and doubles as an awake check for paired-but-sleeping devices.
                let mut feat = vec![0u8; feature_len];
                if !get_feature_report(handle, 0x05, &mut feat) {
                    unsafe { CloseHandle(handle) };
                    continue;
                }
                if bt_candidate.is_none() {
                    bt_candidate = Some((handle, pid, input_len, output_len, feature_len));
                } else {
                    unsafe { CloseHandle(handle) };
                }
            } else {
                // Prefer wired USB immediately; release any earlier BT handle.
                if let Some((bt_handle, ..)) = bt_candidate.take() {
                    unsafe { CloseHandle(bt_handle) };
                }
                return Self::from_open(
                    handle,
                    pid,
                    Transport::Usb,
                    input_len,
                    output_len,
                    feature_len,
                );
            }
        }

        if let Some((handle, pid, input_len, output_len, feature_len)) = bt_candidate {
            return Self::from_open(
                handle,
                pid,
                Transport::Bluetooth,
                input_len,
                output_len,
                feature_len,
            );
        }
        None
    }

    fn from_open(
        handle: HANDLE,
        pid: u16,
        transport: Transport,
        input_len: usize,
        output_len: usize,
        feature_len: usize,
    ) -> Option<Self> {
        let write_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if write_event.is_null() {
            unsafe { CloseHandle(handle) };
            return None;
        }

        let state = Arc::new(SharedState {
            alive: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            battery_percent: AtomicU8::new(0),
            charging: AtomicBool::new(false),
            headphones: AtomicBool::new(false),
        });
        let reader_state = Arc::clone(&state);
        let raw_handle = handle as usize;
        let reader = std::thread::Builder::new()
            .name("dualsense-hid-reader".into())
            .spawn(move || {
                read_loop(
                    raw_handle as HANDLE,
                    transport,
                    input_len,
                    feature_len,
                    reader_state,
                );
            })
            .ok();

        let base = if pid == DUALSENSE_EDGE_PID {
            "DualSense Edge"
        } else {
            "DualSense"
        };
        let suffix = match transport {
            Transport::Usb => "USB",
            Transport::Bluetooth => "BT",
        };

        Some(Self {
            handle,
            write_event,
            write_lock: Mutex::new(()),
            state,
            reader,
            transport,
            model_name: format!("{base} ({suffix})"),
            input_len,
            output_len,
        })
    }

    pub fn transport(&self) -> Transport {
        self.transport
    }

    pub fn output_len(&self) -> usize {
        self.output_len
    }

    pub fn is_alive(&self) -> bool {
        self.state.alive.load(Ordering::Acquire)
    }

    pub fn headphones_plugged(&self) -> bool {
        self.state.headphones.load(Ordering::Acquire)
    }

    pub fn status(&self) -> ControllerStatus {
        ControllerStatus {
            connected: self.is_alive(),
            is_bluetooth: self.transport == Transport::Bluetooth,
            model_name: self.model_name.clone(),
            battery_percent: self.state.battery_percent.load(Ordering::Relaxed),
            charging: self.state.charging.load(Ordering::Relaxed),
            headphones_plugged: self.headphones_plugged(),
            input_len: self.input_len,
            output_len: self.output_len,
        }
    }

    pub fn send(&self, report: &[u8]) -> bool {
        let _guard = self.write_lock.lock().unwrap_or_else(PoisonError::into_inner);
        write_overlapped(self.handle, self.write_event, report)
    }
}

impl Drop for DualSenseDevice {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        unsafe {
            CloseHandle(self.write_event);
            CloseHandle(self.handle);
        }
    }
}

/// Checks if a wired USB DualSense HID interface is currently present without
/// taking ownership (used so a Bluetooth connection can hot-switch to USB).
pub fn usb_present() -> bool {
    for path in enumerate_hid_paths() {
        let lower = String::from_utf16_lossy(&path).to_ascii_lowercase();
        if !lower.contains("054c") || lower.contains("{00001124-") {
            continue;
        }
        if lower.contains("pid_0ce6") || lower.contains("pid_0df2") {
            return true;
        }
    }
    false
}

fn read_loop(
    handle: HANDLE,
    transport: Transport,
    input_len: usize,
    feature_len: usize,
    state: Arc<SharedState>,
) {
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if event.is_null() {
        state.alive.store(false, Ordering::Release);
        return;
    }

    let mut buf = vec![0u8; input_len];
    let mut feat = vec![0u8; feature_len];

    while !state.stop.load(Ordering::Acquire) {
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event;
        let mut got = 0u32;
        let started = unsafe {
            ReadFile(
                handle,
                buf.as_mut_ptr(),
                buf.len() as u32,
                std::ptr::null_mut(),
                &mut overlapped,
            )
        };
        if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
            break;
        }
        let mut ok = false;
        loop {
            let done = unsafe {
                GetOverlappedResultEx(handle, &overlapped, &mut got, READ_TIMEOUT_MS, 0)
            };
            if done != 0 {
                ok = got > 0;
                break;
            }
            if unsafe { GetLastError() } != WAIT_TIMEOUT {
                break;
            }
            if state.stop.load(Ordering::Acquire) {
                unsafe {
                    CancelIoEx(handle, &overlapped);
                    GetOverlappedResult(handle, &overlapped, &mut got, 1);
                }
                break;
            }
            // Over Bluetooth, Windows can keep the handle open after power-off;
            // probe with feature report 0x05 to detect disconnection.
            if transport == Transport::Bluetooth && !get_feature_report(handle, 0x05, &mut feat) {
                unsafe {
                    CancelIoEx(handle, &overlapped);
                    GetOverlappedResult(handle, &overlapped, &mut got, 1);
                }
                break;
            }
        }
        if !ok {
            break;
        }
        if let Some((pct, charging, jack)) = parse_input_status(&buf[..got as usize], transport) {
            state.battery_percent.store(pct, Ordering::Relaxed);
            state.charging.store(charging, Ordering::Relaxed);
            state.headphones.store(jack, Ordering::Release);
        }
    }

    state.alive.store(false, Ordering::Release);
    unsafe { CloseHandle(event) };
}

fn get_feature_report(handle: HANDLE, report_id: u8, buf: &mut [u8]) -> bool {
    buf.fill(0);
    buf[0] = report_id;
    unsafe { HidD_GetFeature(handle, buf.as_mut_ptr().cast(), buf.len() as u32) }
}

fn write_overlapped(handle: HANDLE, event: HANDLE, report: &[u8]) -> bool {
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.hEvent = event;
    let mut written = 0u32;
    let started = unsafe {
        WriteFile(
            handle,
            report.as_ptr(),
            report.len() as u32,
            std::ptr::null_mut(),
            &mut overlapped,
        )
    };
    if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
        return false;
    }
    if unsafe { GetOverlappedResultEx(handle, &overlapped, &mut written, WRITE_TIMEOUT_MS, 0) } != 0
    {
        return true;
    }
    unsafe {
        CancelIoEx(handle, &overlapped);
        GetOverlappedResult(handle, &overlapped, &mut written, 1);
    }
    false
}

fn open_hid(path: &[u16]) -> Option<(HANDLE, u16, usize, usize, usize)> {
    let mut wide = path.to_vec();
    wide.push(0);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }

    let mut attrs = HIDD_ATTRIBUTES {
        Size: size_of::<HIDD_ATTRIBUTES>() as u32,
        ..Default::default()
    };
    if !unsafe { HidD_GetAttributes(handle, &mut attrs) } || attrs.VendorID != SONY_VID {
        unsafe { CloseHandle(handle) };
        return None;
    }

    let mut preparsed = 0;
    if !unsafe { HidD_GetPreparsedData(handle, &mut preparsed) } {
        unsafe { CloseHandle(handle) };
        return None;
    }
    let mut caps = HIDP_CAPS::default();
    let status = unsafe { HidP_GetCaps(preparsed, &mut caps) };
    unsafe { HidD_FreePreparsedData(preparsed) };
    if status != HIDP_STATUS_SUCCESS {
        unsafe { CloseHandle(handle) };
        return None;
    }

    Some((
        handle,
        attrs.ProductID,
        usize::from(caps.InputReportByteLength),
        usize::from(caps.OutputReportByteLength),
        usize::from(caps.FeatureReportByteLength),
    ))
}

fn enumerate_hid_paths() -> Vec<Vec<u16>> {
    let mut paths = Vec::new();
    let mut guid = unsafe { std::mem::zeroed() };
    unsafe { HidD_GetHidGuid(&mut guid) };
    let set = unsafe {
        SetupDiGetClassDevsW(
            &guid,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if set == INVALID_HANDLE_VALUE as isize {
        return paths;
    }
    let mut index = 0u32;
    loop {
        let mut iface = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        if unsafe { SetupDiEnumDeviceInterfaces(set, std::ptr::null(), &guid, index, &mut iface) } == 0
        {
            break;
        }
        index += 1;
        let mut needed = 0u32;
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                set,
                &iface,
                std::ptr::null_mut(),
                0,
                &mut needed,
                std::ptr::null_mut(),
            );
        }
        if needed == 0 {
            continue;
        }
        let mut buf = vec![0u8; needed as usize];
        let detail = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        unsafe {
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        }
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                set,
                &iface,
                detail,
                needed,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        } == 0
        {
            continue;
        }
        let start = unsafe { std::ptr::addr_of!((*detail).DevicePath).cast::<u16>() };
        let room = (needed as usize
            - std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath))
            / 2;
        let wide = unsafe { std::slice::from_raw_parts(start, room) };
        let end = wide.iter().position(|&c| c == 0).unwrap_or(room);
        paths.push(wide[..end].to_vec());
    }
    unsafe { SetupDiDestroyDeviceInfoList(set) };
    paths
}
