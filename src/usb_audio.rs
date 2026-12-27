//! Wired USB DualSense 4-channel WASAPI render output.
//!
//! Channel mapping on the DualSense USB Audio Class endpoint:
//! - Ch 1–2: Built-in speaker (or 3.5 mm headphone jack)
//! - Ch 3–4: Left / right voice-coil HD haptic actuators

use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, IAudioClient, IAudioRenderClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::core::GUID;

use crate::capture::{
    KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_EXTENSIBLE, WAVE_FORMAT_IEEE_FLOAT, device_id,
    device_name,
};

const BUFFER_HNS: i64 = 400_000; // 40 ms shared-mode buffer
const TARGET_MS: u32 = 25;

/// Active 4-channel WASAPI render stream for a wired USB DualSense.
pub struct UsbAudioOutput {
    client: IAudioClient,
    render: IAudioRenderClient,
    device_id: String,
    sample_rate: u32,
    channels: usize,
    is_float: bool,
    buffer_frames: u32,
    target_frames: u32,
    interleaved: Vec<f32>,
}

impl UsbAudioOutput {
    /// Finds and opens the first active 4-channel DualSense USB render endpoint.
    ///
    /// Caller must have initialized COM (`CoInitializeEx`) on this thread.
    pub fn open_first() -> Option<Self> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
        let collection = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }.ok()?;
        let count = unsafe { collection.GetCount() }.ok()?;

        for i in 0..count {
            let Ok(device) = (unsafe { collection.Item(i) }) else {
                continue;
            };
            let Some(name) = (unsafe { device_name(&device) }) else {
                continue;
            };
            if !is_dualsense_endpoint(&name) {
                continue;
            }
            let Ok(client) = (unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }) else {
                continue;
            };
            let Ok(fmt_ptr) = (unsafe { client.GetMixFormat() }) else {
                continue;
            };
            if fmt_ptr.is_null() {
                continue;
            }
            let fmt = unsafe { *fmt_ptr };
            let channels = usize::from(fmt.nChannels);
            let sample_rate = fmt.nSamplesPerSec;
            let bits = fmt.wBitsPerSample;
            let is_float = fmt.wFormatTag == WAVE_FORMAT_IEEE_FLOAT
                || (fmt.wFormatTag == WAVE_FORMAT_EXTENSIBLE && fmt.cbSize >= 22 && unsafe {
                    let sub = fmt_ptr.cast::<u8>().add(24).cast::<GUID>().read_unaligned();
                    sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
                });

            if channels < 4 || !(is_float && bits == 32 || !is_float && bits == 16) {
                unsafe { CoTaskMemFree(Some(fmt_ptr.cast())) };
                continue;
            }

            let init_res = unsafe {
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, fmt_ptr, None)
            };
            unsafe { CoTaskMemFree(Some(fmt_ptr.cast())) };
            if init_res.is_err() {
                continue;
            }
            let Ok(buffer_frames) = (unsafe { client.GetBufferSize() }) else {
                continue;
            };
            let Ok(render) = (unsafe { client.GetService::<IAudioRenderClient>() }) else {
                continue;
            };
            if (unsafe { client.Start() }).is_err() {
                continue;
            }

            let id = unsafe { device_id(&device) }.unwrap_or_default();
            let target_frames = (sample_rate / 1000 * TARGET_MS).clamp(128, buffer_frames);
            return Some(Self {
                client,
                render,
                device_id: id,
                sample_rate,
                channels,
                is_float,
                buffer_frames,
                target_frames,
                interleaved: vec![0.0; buffer_frames as usize * channels],
            });
        }
        None
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// How many additional frames fit before hitting `target_frames`.
    pub fn available_frames(&self) -> Result<usize, windows::core::Error> {
        let padding = unsafe { self.client.GetCurrentPadding()? };
        Ok(self.target_frames.saturating_sub(padding) as usize)
    }

    /// Writes `speaker` (Ch 1–2) and `haptics` (Ch 3–4) interleaved PCM frames.
    /// Both slices may be shorter than `count`; missing frames are zero-filled.
    pub fn write_frames(
        &mut self,
        count: usize,
        speaker: &[[f32; 2]],
        haptics: &[[f32; 2]],
    ) -> Result<(), windows::core::Error> {
        let n = count.min(self.buffer_frames as usize);
        if n == 0 {
            return Ok(());
        }
        let total = n * self.channels;
        let out = &mut self.interleaved[..total];
        out.fill(0.0);
        for (i, slot) in out.chunks_exact_mut(self.channels).enumerate() {
            if let Some(&[sl, sr]) = speaker.get(i) {
                slot[0] = sl.clamp(-1.0, 1.0);
                slot[1] = sr.clamp(-1.0, 1.0);
            }
            if let Some(&[hl, hr]) = haptics.get(i) {
                slot[2] = hl.clamp(-1.0, 1.0);
                slot[3] = hr.clamp(-1.0, 1.0);
            }
        }

        let ptr = unsafe { self.render.GetBuffer(n as u32)? };
        if self.is_float {
            unsafe {
                std::ptr::copy_nonoverlapping(out.as_ptr(), ptr.cast::<f32>(), total);
            }
        } else {
            let dst = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<i16>(), total) };
            for (d, &s) in dst.iter_mut().zip(out.iter()) {
                *d = (s * 32767.0).round() as i16;
            }
        }
        unsafe { self.render.ReleaseBuffer(n as u32, 0) }
    }
}

impl Drop for UsbAudioOutput {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

fn is_dualsense_endpoint(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("dualsense") || lower.contains("wireless controller")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_dualsense_endpoint_names() {
        assert!(is_dualsense_endpoint("Speakers (DualSense Wireless Controller)"));
        assert!(is_dualsense_endpoint("Speakers (2- Wireless Controller)"));
        assert!(!is_dualsense_endpoint("Headphones (Realtek(R) Audio)"));
    }
}
