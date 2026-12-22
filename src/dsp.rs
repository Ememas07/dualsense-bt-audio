//! Audio DSP primitives: biquad filters, continuous-phase Catmull-Rom
//! fractional resampler, speaker conditioning, and audio-to-haptics extraction.

use std::collections::VecDeque;

use crate::protocol::{BT_EFFECTIVE_SPEAKER_RATE, BT_HAPTICS_RATE, HAPTICS_FRAMES, HAPTICS_SAMPLES};

/// Direct Form II transposed 2nd-order biquad filter (Butterworth `Q = 1/sqrt(2)`).
#[derive(Debug, Clone)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    pub fn lowpass(sample_rate: f64, cutoff_hz: f64) -> Self {
        let fc = cutoff_hz.clamp(20.0, sample_rate * 0.45);
        let w0 = std::f64::consts::TAU * fc / sample_rate;
        let (sin_w, cos_w) = w0.sin_cos();
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let alpha = sin_w / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (((1.0 - cos_w) * 0.5) / a0) as f32,
            b1: ((1.0 - cos_w) / a0) as f32,
            b2: (((1.0 - cos_w) * 0.5) / a0) as f32,
            a1: ((-2.0 * cos_w) / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn highpass(sample_rate: f64, cutoff_hz: f64) -> Self {
        let fc = cutoff_hz.clamp(20.0, sample_rate * 0.45);
        let w0 = std::f64::consts::TAU * fc / sample_rate;
        let (sin_w, cos_w) = w0.sin_cos();
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let alpha = sin_w / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (((1.0 + cos_w) * 0.5) / a0) as f32,
            b1: (-(1.0 + cos_w) / a0) as f32,
            b2: (((1.0 + cos_w) * 0.5) / a0) as f32,
            a1: ((-2.0 * cos_w) / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

#[inline]
fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.90;
    const HEADROOM: f32 = 1.0 - KNEE;
    let abs = x.abs();
    if abs <= KNEE {
        x
    } else {
        let limited = KNEE + HEADROOM * ((abs - KNEE) / HEADROOM).tanh();
        x.signum() * limited.min(1.0)
    }
}

#[inline]
fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    0.5 * ((2.0 * y1)
        + (-y0 + y2) * t
        + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t * t
        + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t * t * t)
}

/// Streaming mono cubic Catmull-Rom resampler with arbitrary `src_rate -> dst_rate`.
pub struct FractionalResampler {
    buf: VecDeque<f32>,
    step: f64,
    pos: f64,
    src_rate: f64,
    dst_rate: f64,
}

impl FractionalResampler {
    pub fn new(src_rate: f64, dst_rate: f64) -> Self {
        let mut buf = VecDeque::with_capacity(4096);
        buf.push_back(0.0);
        Self {
            buf,
            step: src_rate / dst_rate,
            pos: 1.0,
            src_rate,
            dst_rate,
        }
    }

    pub fn set_rates(&mut self, src_rate: f64, dst_rate: f64) {
        if (self.src_rate - src_rate).abs() > 0.5 || (self.dst_rate - dst_rate).abs() > 0.5 {
            self.src_rate = src_rate;
            self.dst_rate = dst_rate;
            self.step = src_rate / dst_rate;
            self.reset();
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.buf.push_back(0.0);
        self.pos = 1.0;
    }

    pub fn push(&mut self, sample: f32) {
        self.buf.push_back(sample);
        // Prevent unbounded growth if paused.
        let max_len = (self.src_rate * 0.25) as usize;
        if self.buf.len() > max_len.max(4096) {
            let excess = self.buf.len() - max_len.max(4096);
            self.buf.drain(..excess);
            self.pos = (self.pos - excess as f64).max(1.0);
        }
    }

    pub fn can_pop(&self, out_len: usize) -> bool {
        if out_len == 0 {
            return true;
        }
        let last_pos = self.pos + (out_len - 1) as f64 * self.step;
        let needed_idx = last_pos.floor() as usize + 2;
        self.buf.len() > needed_idx
    }

    /// Generates `out.len()` resampled samples if enough input is buffered.
    /// Returns `true` if output was filled, `false` (leaving `out` untouched) otherwise.
    pub fn pop_block(&mut self, out: &mut [f32]) -> bool {
        if !self.can_pop(out.len()) {
            return false;
        }
        for sample in out.iter_mut() {
            let idx = self.pos.floor() as usize;
            let t = (self.pos - idx as f64) as f32;
            let y0 = self.buf[idx - 1];
            let y1 = self.buf[idx];
            let y2 = self.buf[idx + 1];
            let y3 = self.buf[idx + 2];
            *sample = catmull_rom(y0, y1, y2, y3, t);
            self.pos += self.step;
        }
        let drop_n = (self.pos.floor() as usize).saturating_sub(1);
        if drop_n > 0 {
            self.buf.drain(..drop_n);
            self.pos -= drop_n as f64;
        }
        true
    }
}

/// Conditions mono desktop audio for the DualSense internal speaker and
/// resamples from the capture device's rate to the BT effective `45_000 Hz`.
pub struct SpeakerProcessor {
    src_rate: f64,
    hpf: Biquad,
    resampler: FractionalResampler,
}

impl SpeakerProcessor {
    pub fn new(src_rate: u32) -> Self {
        let sr = src_rate.max(8_000) as f64;
        Self {
            src_rate: sr,
            hpf: Biquad::highpass(sr, 200.0),
            resampler: FractionalResampler::new(sr, BT_EFFECTIVE_SPEAKER_RATE),
        }
    }

    pub fn set_sample_rate(&mut self, src_rate: u32) {
        let sr = src_rate.max(8_000) as f64;
        if (self.src_rate - sr).abs() > 0.5 {
            self.src_rate = sr;
            self.hpf = Biquad::highpass(sr, 200.0);
            self.resampler.set_rates(sr, BT_EFFECTIVE_SPEAKER_RATE);
        }
    }

    pub fn reset(&mut self) {
        self.hpf.reset();
        self.resampler.reset();
    }

    pub fn push_stereo(&mut self, frames: &[[f32; 2]], highpass: bool, gain: f32) -> f32 {
        let mut peak = 0.0f32;
        for &[l, r] in frames {
            let mut mono = (l + r) * 0.5;
            if highpass {
                mono = self.hpf.process(mono);
            }
            let out = soft_limit(mono * gain);
            peak = peak.max(out.abs());
            self.resampler.push(out);
        }
        peak
    }

    pub fn pop_opus_frame(&mut self, out: &mut [f32; 480]) -> bool {
        self.resampler.pop_block(out)
    }
}

/// Extracts stereo low-frequency haptic signals from desktop audio, resamples
/// to `3_000 Hz`, and quantizes to signed 8-bit PCM for the DualSense voice coils.
pub struct HapticsProcessor {
    src_rate: f64,
    cutoff_hz: f64,
    lpf_l: Biquad,
    lpf_r: Biquad,
    resamp_l: FractionalResampler,
    resamp_r: FractionalResampler,
}

impl HapticsProcessor {
    pub fn new(src_rate: u32, cutoff_hz: f32) -> Self {
        let sr = src_rate.max(8_000) as f64;
        let fc = (cutoff_hz as f64).clamp(60.0, 1000.0);
        Self {
            src_rate: sr,
            cutoff_hz: fc,
            lpf_l: Biquad::lowpass(sr, fc),
            lpf_r: Biquad::lowpass(sr, fc),
            resamp_l: FractionalResampler::new(sr, BT_HAPTICS_RATE),
            resamp_r: FractionalResampler::new(sr, BT_HAPTICS_RATE),
        }
    }

    pub fn configure(&mut self, src_rate: u32, cutoff_hz: f32) {
        let sr = src_rate.max(8_000) as f64;
        let fc = (cutoff_hz as f64).clamp(60.0, 1000.0);
        if (self.src_rate - sr).abs() > 0.5 {
            self.src_rate = sr;
            self.cutoff_hz = fc;
            self.lpf_l = Biquad::lowpass(sr, fc);
            self.lpf_r = Biquad::lowpass(sr, fc);
            self.resamp_l.set_rates(sr, BT_HAPTICS_RATE);
            self.resamp_r.set_rates(sr, BT_HAPTICS_RATE);
        } else if (self.cutoff_hz - fc).abs() > 1.0 {
            self.cutoff_hz = fc;
            self.lpf_l = Biquad::lowpass(sr, fc);
            self.lpf_r = Biquad::lowpass(sr, fc);
        }
    }

    pub fn reset(&mut self) {
        self.lpf_l.reset();
        self.lpf_r.reset();
        self.resamp_l.reset();
        self.resamp_r.reset();
    }

    pub fn push_stereo(&mut self, frames: &[[f32; 2]], intensity: f32) {
        for &[l, r] in frames {
            let hl = soft_limit(self.lpf_l.process(l) * intensity);
            let hr = soft_limit(self.lpf_r.process(r) * intensity);
            self.resamp_l.push(hl);
            self.resamp_r.push(hr);
        }
    }

    /// Pops 32 stereo frames (64 `i8` samples) and returns `(peak_l, peak_r)` in `0.0..=1.0`.
    pub fn pop_block(&mut self, out: &mut [i8; HAPTICS_SAMPLES]) -> Option<(f32, f32)> {
        if !self.resamp_l.can_pop(HAPTICS_FRAMES) || !self.resamp_r.can_pop(HAPTICS_FRAMES) {
            return None;
        }
        let mut bl = [0.0f32; HAPTICS_FRAMES];
        let mut br = [0.0f32; HAPTICS_FRAMES];
        self.resamp_l.pop_block(&mut bl);
        self.resamp_r.pop_block(&mut br);
        let (mut peak_l, mut peak_r) = (0.0f32, 0.0f32);
        for i in 0..HAPTICS_FRAMES {
            let l = bl[i].clamp(-1.0, 1.0);
            let r = br[i].clamp(-1.0, 1.0);
            peak_l = peak_l.max(l.abs());
            peak_r = peak_r.max(r.abs());
            out[i * 2] = (l * 127.0).round() as i8;
            out[i * 2 + 1] = (r * 127.0).round() as i8;
        }
        Some((peak_l, peak_r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_resampler_preserves_pitch_across_blocks() {
        for src_rate in [48_000.0f64, 44_100.0, 96_000.0] {
            let mut res = FractionalResampler::new(src_rate, 45_000.0);
            let mut input_idx = 0usize;
            let mut out = [0.0f32; 480];
            let mut collected = Vec::new();
            while collected.len() < 480 * 8 {
                for _ in 0..256 {
                    let s = (std::f64::consts::TAU * 440.0 * input_idx as f64 / src_rate).sin();
                    res.push(s as f32);
                    input_idx += 1;
                }
                while res.pop_block(&mut out) {
                    collected.extend_from_slice(&out);
                }
            }
            // Output should match a pure 440 Hz sine wave clocked at 45_000 Hz
            // (shifted by the initial 1-sample Catmull-Rom history offset).
            let mut max_err = 0.0f32;
            for (k, &y) in collected[..480 * 8].iter().enumerate() {
                let expected = (std::f64::consts::TAU * 440.0 * (k as f64 / 45_000.0)).sin() as f32;
                max_err = max_err.max((y - expected).abs());
            }
            assert!(max_err < 0.005, "src_rate={src_rate} max_err={max_err}");
        }
    }

    #[test]
    fn biquad_lowpass_and_highpass_attenuate_stopband() {
        let sr = 48_000.0;
        let rms_of = |mut f: Biquad, freq: f64| -> f32 {
            let mut sum = 0.0f32;
            let n = 4800usize;
            for i in 0..n {
                let x = (std::f64::consts::TAU * freq * i as f64 / sr).sin() as f32;
                let y = f.process(x);
                if i >= 1200 {
                    sum += y * y;
                }
            }
            (sum / (n - 1200) as f32).sqrt()
        };

        let lp_pass = rms_of(Biquad::lowpass(sr, 180.0), 80.0);
        let lp_stop = rms_of(Biquad::lowpass(sr, 180.0), 2000.0);
        assert!(lp_pass > 0.6 && lp_stop < 0.02, "lp pass={lp_pass} stop={lp_stop}");

        let hp_stop = rms_of(Biquad::highpass(sr, 200.0), 50.0);
        let hp_pass = rms_of(Biquad::highpass(sr, 200.0), 1000.0);
        assert!(hp_pass > 0.65 && hp_stop < 0.08, "hp pass={hp_pass} stop={hp_stop}");
    }

    #[test]
    fn soft_limit_stays_linear_below_knee_and_reaches_near_full_scale() {
        for x in [-0.9f32, -0.5, 0.0, 0.5, 0.9] {
            assert_eq!(soft_limit(x), x);
        }
        let mut prev = -1.0f32;
        for step in -500..=500 {
            let x = step as f32 / 100.0;
            let y = soft_limit(x);
            assert!((-1.0..=1.0).contains(&y));
            assert!(y >= prev, "non-monotonic at x={x}: {y} < {prev}");
            prev = y;
        }
        assert!(soft_limit(5.0) > 0.995);
        assert!(soft_limit(-5.0) < -0.995);
    }
}
