//! Safe Rust wrapper around the vendored Xiph.Org `libopus` 1.5.2 encoder.

use std::ffi::{c_int, c_uchar, c_void};

#[allow(non_camel_case_types)]
type opus_int32 = i32;

unsafe extern "C" {
    fn opus_encoder_create(
        fs: opus_int32,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut c_void;
    fn opus_encode_float(
        st: *mut c_void,
        pcm: *const f32,
        frame_size: c_int,
        data: *mut c_uchar,
        max_data_bytes: opus_int32,
    ) -> opus_int32;
    fn opus_encoder_ctl(st: *mut c_void, request: c_int, ...) -> c_int;
    fn opus_encoder_destroy(st: *mut c_void);
}

const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
const OPUS_SET_VBR_REQUEST: c_int = 4006;
const OPUS_SET_COMPLEXITY_REQUEST: c_int = 4010;
const OPUS_RESET_STATE: c_int = 4028;

/// Opus error code returned by `libopus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusError(pub i32);

impl std::fmt::Display for OpusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "libopus error {}", self.0)
    }
}

impl std::error::Error for OpusError {}

/// Opus coding mode (`OPUS_APPLICATION_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
#[allow(dead_code)]
pub enum Application {
    Voip = 2048,
    Audio = 2049,
    RestrictedLowDelay = 2051,
}

/// Thread-movable stateful Opus encoder.
pub struct OpusEncoder {
    st: *mut c_void,
    channels: usize,
}

// SAFETY: A `libopus` encoder instance has no thread affinity and requires `&mut self` for all calls.
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    pub fn new(rate: u32, channels: usize, app: Application) -> Result<Self, OpusError> {
        let mut err = 0;
        // SAFETY: Valid primitive arguments and writable `err` out-pointer.
        let st = unsafe {
            opus_encoder_create(rate as opus_int32, channels as c_int, app as c_int, &mut err)
        };
        if st.is_null() || err != 0 {
            if !st.is_null() {
                // SAFETY: Owned pointer returned by `opus_encoder_create`.
                unsafe { opus_encoder_destroy(st) };
            }
            return Err(OpusError(err));
        }
        Ok(Self { st, channels })
    }

    pub fn set_bitrate(&mut self, bps: i32) -> Result<(), OpusError> {
        // SAFETY: Valid encoder handle and `OPUS_SET_BITRATE_REQUEST` takes one `opus_int32`.
        let r = unsafe { opus_encoder_ctl(self.st, OPUS_SET_BITRATE_REQUEST, bps as opus_int32) };
        if r < 0 { Err(OpusError(r)) } else { Ok(()) }
    }

    pub fn set_vbr(&mut self, vbr: bool) -> Result<(), OpusError> {
        // SAFETY: Valid encoder handle and `OPUS_SET_VBR_REQUEST` takes one `opus_int32`.
        let r = unsafe { opus_encoder_ctl(self.st, OPUS_SET_VBR_REQUEST, opus_int32::from(vbr)) };
        if r < 0 { Err(OpusError(r)) } else { Ok(()) }
    }

    pub fn set_complexity(&mut self, complexity: i32) -> Result<(), OpusError> {
        // SAFETY: Valid encoder handle and `OPUS_SET_COMPLEXITY_REQUEST` takes one `opus_int32`.
        let r = unsafe {
            opus_encoder_ctl(
                self.st,
                OPUS_SET_COMPLEXITY_REQUEST,
                complexity.clamp(0, 10) as opus_int32,
            )
        };
        if r < 0 { Err(OpusError(r)) } else { Ok(()) }
    }

    pub fn reset_state(&mut self) -> Result<(), OpusError> {
        // SAFETY: Valid encoder handle and `OPUS_RESET_STATE` takes no arguments.
        let r = unsafe { opus_encoder_ctl(self.st, OPUS_RESET_STATE) };
        if r < 0 { Err(OpusError(r)) } else { Ok(()) }
    }

    pub fn encode_float(
        &mut self,
        pcm: &[f32],
        frame_size: usize,
        out: &mut [u8],
    ) -> Result<usize, OpusError> {
        let Some(needed) = frame_size.checked_mul(self.channels) else {
            return Err(OpusError(-1));
        };
        if self.channels == 0 || pcm.len() < needed || out.is_empty() {
            return Err(OpusError(-1));
        }
        let max_bytes = i32::try_from(out.len()).unwrap_or(i32::MAX);
        // SAFETY: Valid encoder handle, checked input slice length, and writable output buffer.
        let n = unsafe {
            opus_encode_float(
                self.st,
                pcm.as_ptr(),
                frame_size as c_int,
                out.as_mut_ptr(),
                max_bytes,
            )
        };
        if n < 0 {
            Err(OpusError(n))
        } else {
            Ok(n as usize)
        }
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        // SAFETY: Exclusively owned encoder handle.
        unsafe { opus_encoder_destroy(self.st) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn opus_decoder_create(fs: opus_int32, channels: c_int, error: *mut c_int) -> *mut c_void;
        fn opus_decode_float(
            st: *mut c_void,
            data: *const c_uchar,
            len: opus_int32,
            pcm: *mut f32,
            frame_size: c_int,
            decode_fec: c_int,
        ) -> c_int;
        fn opus_decoder_destroy(st: *mut c_void);
    }

    #[test]
    fn encodes_exact_200_byte_celt_mono_cbr_frames_and_roundtrips() {
        const RATE: u32 = 48_000;
        const FRAMES: usize = 480;

        let mut enc = OpusEncoder::new(RATE, 1, Application::RestrictedLowDelay).unwrap();
        enc.set_bitrate(160_000).unwrap();
        enc.set_vbr(false).unwrap();
        enc.set_complexity(5).unwrap();

        let mut dec_err = 0;
        let dec = unsafe { opus_decoder_create(RATE as i32, 1, &mut dec_err) };
        assert!(!dec.is_null() && dec_err == 0);

        let mut pcm = [0.0f32; FRAMES];
        let mut decoded = [0.0f32; FRAMES];
        let mut pkt = [0u8; 256];
        let mut peak = 0.0f32;

        for block in 0..20 {
            for (i, sample) in pcm.iter_mut().enumerate() {
                let t = (block * FRAMES + i) as f32 / RATE as f32;
                *sample = 0.35 * (std::f32::consts::TAU * 440.0 * t).sin();
            }
            let len = enc.encode_float(&pcm, FRAMES, &mut pkt).unwrap();
            assert_eq!(len, 200);
            assert_eq!(pkt[0], 0xF0, "expected CELT fullband 10 ms mono TOC");

            let n = unsafe {
                opus_decode_float(dec, pkt.as_ptr(), len as i32, decoded.as_mut_ptr(), FRAMES as i32, 0)
            };
            assert_eq!(n, FRAMES as i32);
            if block >= 5 {
                for &s in &decoded {
                    assert!(s.is_finite());
                    peak = peak.max(s.abs());
                }
            }
        }
        unsafe { opus_decoder_destroy(dec) };
        assert!(peak > 0.15, "decoded peak too low: {peak}");

        assert!(enc.encode_float(&[0.0; 10], FRAMES, &mut pkt).is_err());
        assert!(enc.encode_float(&pcm, FRAMES, &mut []).is_err());
        enc.reset_state().unwrap();
    }
}
