//! Real-time streaming engine tying together WASAPI loopback capture,
//! DSP conditioning/resampling, `libopus` encoding (BT), and DualSense HID /
//! 4-channel WASAPI output (USB).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};

use crate::capture::LoopbackCapture;
use crate::config::AppConfig;
use crate::dsp::{HapticsProcessor, SpeakerProcessor, UsbProcessor};
use crate::hid::{DualSenseDevice, usb_present};
use crate::opus::{Application, OpusEncoder};
use crate::protocol::{
    AudioPath, BT_TICK_NS, ControllerStatus, HAPTICS_SAMPLES, OPUS_BITRATE_BPS, OPUS_ENCODE_RATE,
    OPUS_FRAME_SAMPLES, Transport, build_0x02_control, build_0x31_control, build_0x32_haptics,
    build_0x35_audio,
};
use crate::usb_audio::UsbAudioOutput;

const SILENCE_TAIL_TICKS: u32 = 20;
const SPEAKER_ACTIVE_THRESHOLD: f32 = 0.002;
const HAPTICS_ACTIVE_THRESHOLD: i8 = 1;
const USB_POLL_MS: u64 = 3;

/// Live telemetry displayed by the UI.
#[derive(Debug, Clone, Default)]
pub struct Telemetry {
    pub streaming: bool,
    pub controller: ControllerStatus,
    pub capture_name: String,
    pub capture_rate: u32,
    pub capture_channels: u16,
    pub output_rate: u32,
    pub speaker_peak: f32,
    pub haptic_peak_l: f32,
    pub haptic_peak_r: f32,
    pub packets_per_sec: f32,
    pub avg_interval_ms: f32,
    pub max_interval_ms: f32,
    pub write_failures: u64,
    pub active_mode: &'static str,
    pub status_message: String,
}

struct SharedEngine {
    stop: AtomicBool,
    streaming_wanted: AtomicBool,
    config: Mutex<AppConfig>,
    config_gen: AtomicU64,
    test_tone_ticks: AtomicU32,
    test_haptic_ticks: AtomicU32,
    telemetry: Mutex<Telemetry>,
}

/// Handle controlling the background DualSense audio engine thread.
pub struct EngineHandle {
    shared: Arc<SharedEngine>,
    thread: Option<JoinHandle<()>>,
}

impl EngineHandle {
    pub fn start(initial: AppConfig) -> Self {
        let streaming_wanted = initial.auto_start;
        let shared = Arc::new(SharedEngine {
            stop: AtomicBool::new(false),
            streaming_wanted: AtomicBool::new(streaming_wanted),
            config: Mutex::new(initial),
            config_gen: AtomicU64::new(1),
            test_tone_ticks: AtomicU32::new(0),
            test_haptic_ticks: AtomicU32::new(0),
            telemetry: Mutex::new(Telemetry {
                active_mode: "Idle",
                status_message: "Looking for DualSense (USB or Bluetooth)...".into(),
                ..Default::default()
            }),
        });
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("dualsense-audio-engine".into())
            .spawn(move || engine_loop(thread_shared))
            .ok();
        Self { shared, thread }
    }

    pub fn update_config(&self, cfg: AppConfig) {
        *self.shared.config.lock().unwrap_or_else(PoisonError::into_inner) = cfg;
        self.shared.config_gen.fetch_add(1, Ordering::AcqRel);
    }

    pub fn set_streaming(&self, on: bool) {
        self.shared.streaming_wanted.store(on, Ordering::Release);
    }

    pub fn is_streaming(&self) -> bool {
        self.shared.streaming_wanted.load(Ordering::Acquire)
    }

    pub fn trigger_test_tone(&self) {
        // ~1.0 second at 10.667 ms per tick
        self.shared.test_tone_ticks.store(94, Ordering::Release);
    }

    pub fn trigger_test_haptic(&self) {
        // ~0.5 second at 10.667 ms per tick
        self.shared.test_haptic_ticks.store(47, Ordering::Release);
    }

    pub fn telemetry(&self) -> Telemetry {
        self.shared
            .telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct TimerPeriod(u32);
impl Drop for TimerPeriod {
    fn drop(&mut self) {
        unsafe { timeEndPeriod(self.0) };
    }
}

fn build_control_report(
    transport: Transport,
    path: AudioPath,
    hw_vol: u8,
    preamp: u8,
    haptics_mode: bool,
    output_len: usize,
) -> Vec<u8> {
    match transport {
        Transport::Usb => build_0x02_control(path, hw_vol, preamp, haptics_mode, output_len),
        Transport::Bluetooth => build_0x31_control(path, hw_vol, preamp, haptics_mode, output_len),
    }
}

fn engine_loop(shared: Arc<SharedEngine>) {
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let uninit_com = com_hr.is_ok();

    let period = Duration::from_nanos(BT_TICK_NS);
    let mut cfg = shared
        .config
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let mut seen_gen = shared.config_gen.load(Ordering::Acquire);

    let mut encoder = OpusEncoder::new(OPUS_ENCODE_RATE, 1, Application::RestrictedLowDelay)
        .and_then(|mut e| {
            e.set_bitrate(OPUS_BITRATE_BPS)?;
            e.set_vbr(false)?;
            e.set_complexity(5)?;
            Ok(e)
        })
        .ok();
    let mut opus_buf = [0u8; 256];

    let mut capture: Option<LoopbackCapture> = None;
    let mut capture_device_id: Option<String> = None;
    let mut controller: Option<DualSenseDevice> = None;
    let mut usb_out: Option<UsbAudioOutput> = None;
    let mut last_probe = Instant::now() - Duration::from_secs(10);
    let mut last_usb_check = Instant::now() - Duration::from_secs(10);

    let mut spk_proc = SpeakerProcessor::new(48_000);
    let mut hap_proc = HapticsProcessor::new(48_000, cfg.haptics_cutoff_hz);
    let mut usb_proc = UsbProcessor::new(48_000, 48_000, cfg.haptics_cutoff_hz);
    let mut drained = Vec::<[f32; 2]>::with_capacity(2048);
    let mut usb_spk_buf = Vec::<[f32; 2]>::with_capacity(2048);
    let mut usb_hap_buf = Vec::<[f32; 2]>::with_capacity(2048);
    let mut opus_pcm = [0.0f32; OPUS_FRAME_SAMPLES];
    let mut haptics_pcm = [0i8; HAPTICS_SAMPLES];

    let mut sent_ctrl: Option<(AudioPath, u8, u8, bool)> = None;
    let mut counter = 0u8;
    let mut tail_left = 0u32;
    let mut encoder_dirty = false;
    let mut tone_sample_idx = 0u64;
    let mut haptic_sample_idx = 0u64;
    let mut usb_tone_left = 0usize;
    let mut usb_haptic_left = 0usize;

    let mut next_tick = Instant::now();
    let mut prev_send: Option<Instant> = None;
    let mut stat_window = Instant::now();
    let mut stat_sent = 0u64;
    let mut total_failed = 0u64;
    let mut stat_dt_sum_us = 0u128;
    let mut stat_dt_max_us = 0u128;
    let mut stat_dt_count = 0u64;
    let mut ui_spk_peak = 0.0f32;
    let mut ui_hap_l = 0.0f32;
    let mut ui_hap_r = 0.0f32;
    let mut active_mode: &'static str = "Idle";

    let mut timer_guard: Option<TimerPeriod> = None;

    while !shared.stop.load(Ordering::Acquire) {
        let cur_gen = shared.config_gen.load(Ordering::Acquire);
        if cur_gen != seen_gen {
            cfg = shared
                .config
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            seen_gen = cur_gen;
        }

        // Hot-switch from Bluetooth to USB if a cable is plugged in.
        if let Some(dev) = &controller {
            if !dev.is_alive() {
                controller = None;
                usb_out = None;
                sent_ctrl = None;
            } else if dev.transport() == Transport::Bluetooth
                && last_usb_check.elapsed() >= Duration::from_secs(2)
            {
                last_usb_check = Instant::now();
                if usb_present() {
                    let restore = build_0x31_control(
                        AudioPath::Jack,
                        cfg.hw_speaker_volume,
                        cfg.speaker_preamp,
                        false,
                        dev.output_len(),
                    );
                    let _ = dev.send(&restore);
                    controller = None;
                    usb_out = None;
                    sent_ctrl = None;
                }
            }
        }

        if controller.is_none() && last_probe.elapsed() >= Duration::from_millis(1200) {
            last_probe = Instant::now();
            if let Some(dev) = DualSenseDevice::open_first() {
                if dev.transport() == Transport::Usb {
                    usb_out = UsbAudioOutput::open_first();
                } else {
                    usb_out = None;
                }
                controller = Some(dev);
                sent_ctrl = None;
                spk_proc.reset();
                hap_proc.reset();
                usb_proc.reset();
            }
        }

        let want_stream = shared.streaming_wanted.load(Ordering::Acquire);
        let test_tone = shared.test_tone_ticks.load(Ordering::Acquire) > 0 || usb_tone_left > 0;
        let test_haptic =
            shared.test_haptic_ticks.load(Ordering::Acquire) > 0 || usb_haptic_left > 0;
        let active = (want_stream || test_tone || test_haptic) && controller.is_some();

        if active {
            if timer_guard.is_none() {
                unsafe { timeBeginPeriod(1) };
                timer_guard = Some(TimerPeriod(1));
                next_tick = Instant::now();
            }
        } else {
            if let Some(dev) = &controller
                && let Some((AudioPath::Speaker, vol, pre, _)) = sent_ctrl
            {
                let restore =
                    build_control_report(dev.transport(), AudioPath::Jack, vol, pre, false, dev.output_len());
                let _ = dev.send(&restore);
                sent_ctrl = Some((AudioPath::Jack, vol, pre, false));
            }
            if capture.is_some() {
                capture = None;
                capture_device_id = None;
            }
            if encoder_dirty {
                if let Some(enc) = encoder.as_mut() {
                    let _ = enc.reset_state();
                }
                spk_proc.reset();
                hap_proc.reset();
                encoder_dirty = false;
            }
            usb_proc.reset();
            timer_guard = None;
            prev_send = None;
            tail_left = 0;
            active_mode = "Idle";
            ui_spk_peak *= 0.85;
            ui_hap_l *= 0.85;
            ui_hap_r *= 0.85;

            let ctrl_status = controller.as_ref().map(|c| c.status()).unwrap_or_default();
            let status_message = if !ctrl_status.connected {
                "Waiting for DualSense (plug in USB or wake Bluetooth with PS button)...".to_string()
            } else if !want_stream {
                "Connected — press Start to clone audio".to_string()
            } else {
                "Idle".to_string()
            };
            let mut t = shared
                .telemetry
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            t.streaming = false;
            t.controller = ctrl_status;
            t.speaker_peak = ui_spk_peak;
            t.haptic_peak_l = ui_hap_l;
            t.haptic_peak_r = ui_hap_r;
            t.active_mode = active_mode;
            t.packets_per_sec = 0.0;
            t.status_message = status_message;
            drop(t);

            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        let Some(dev) = controller.as_ref() else {
            continue;
        };
        let transport = dev.transport();

        // Keep USB 4-channel WASAPI endpoint open while on USB.
        if transport == Transport::Usb && usb_out.is_none() && last_usb_check.elapsed() >= Duration::from_secs(1) {
            last_usb_check = Instant::now();
            usb_out = UsbAudioOutput::open_first();
            usb_proc.reset();
        }

        // Prevent self-feedback loop if user picked the DualSense USB endpoint as source.
        let self_loop = transport == Transport::Usb
            && usb_out.as_ref().is_some_and(|u| {
                !u.device_id().is_empty() && cfg.device_id.as_deref() == Some(u.device_id())
            });

        // Start/restart WASAPI loopback capture if needed.
        if want_stream && !self_loop && (capture.is_none() || capture_device_id != cfg.device_id) {
            capture = Some(LoopbackCapture::start(cfg.device_id.clone()));
            capture_device_id = cfg.device_id.clone();
            spk_proc.reset();
            hap_proc.reset();
            usb_proc.reset();
        } else if (!want_stream || self_loop) && capture.is_some() {
            capture = None;
            capture_device_id = None;
        }

        let ctrl_status = dev.status();
        let jack_muted = cfg.mute_on_controller_jack && ctrl_status.headphones_plugged;
        let speaker_on = (cfg.speaker_enabled
            && !jack_muted
            && (transport == Transport::Usb || encoder.is_some()))
            || test_tone;
        let haptics_on = cfg.haptics_enabled || test_haptic;

        // Apply USB `0x02` or BT `0x31` speaker/jack routing and volume/preamp immediately.
        let want_path = if speaker_on {
            AudioPath::Speaker
        } else {
            AudioPath::Jack
        };
        let want_ctrl = (want_path, cfg.hw_speaker_volume, cfg.speaker_preamp, haptics_on);
        if sent_ctrl != Some(want_ctrl) {
            let pkt = build_control_report(
                transport,
                want_ctrl.0,
                want_ctrl.1,
                want_ctrl.2,
                want_ctrl.3,
                dev.output_len(),
            );
            if dev.send(&pkt) {
                sent_ctrl = Some(want_ctrl);
            }
        }

        // Convert UI test button triggers into sample counters for USB mode.
        if transport == Transport::Usb {
            let tone_ticks = shared.test_tone_ticks.swap(0, Ordering::AcqRel);
            if tone_ticks > 0 {
                let sr = usb_out.as_ref().map(|u| u.sample_rate()).unwrap_or(48_000) as usize;
                usb_tone_left = sr; // ~1.0 s
            }
            let hap_ticks = shared.test_haptic_ticks.swap(0, Ordering::AcqRel);
            if hap_ticks > 0 {
                let sr = usb_out.as_ref().map(|u| u.sample_rate()).unwrap_or(48_000) as usize;
                usb_haptic_left = sr / 2; // ~0.5 s
            }

            std::thread::sleep(Duration::from_millis(USB_POLL_MS));

            let mut cap_sr = 48_000u32;
            let mut cap_ch = 2u16;
            let mut cap_name = String::new();
            let mut cap_err = None;
            let mut out_sr = 48_000u32;

            if let Some(u) = usb_out.as_mut() {
                out_sr = u.sample_rate().max(8_000);
                if let Some(cap) = &capture {
                    cap_sr = cap.sample_rate().max(8_000);
                    cap_ch = cap.channels();
                    cap_name = cap.active_name();
                    cap_err = cap.last_error();
                    usb_proc.configure(cap_sr, out_sr, cfg.haptics_cutoff_hz);
                    cap.drain_frames(&mut drained);
                    if !drained.is_empty() && !self_loop {
                        let (sp, hl, hr) = usb_proc.push_stereo(
                            &drained,
                            speaker_on && want_stream,
                            cfg.speaker_highpass,
                            cfg.speaker_volume,
                            haptics_on && want_stream,
                            cfg.haptics_intensity,
                        );
                        ui_spk_peak = ui_spk_peak.max(sp);
                        ui_hap_l = ui_hap_l.max(hl);
                        ui_hap_r = ui_hap_r.max(hr);
                    }
                }

                match u.available_frames() {
                    Ok(avail) if avail > 0 => {
                        usb_spk_buf.clear();
                        usb_hap_buf.clear();

                        if usb_tone_left > 0 {
                            let n = avail.min(usb_tone_left);
                            let amp = (0.35 * cfg.speaker_volume).clamp(0.05, 1.0);
                            for _ in 0..n {
                                let t = tone_sample_idx as f32 / out_sr as f32;
                                let s = amp * (std::f32::consts::TAU * 440.0 * t).sin();
                                usb_spk_buf.push([s, s]);
                                tone_sample_idx += 1;
                            }
                            usb_tone_left -= n;
                            ui_spk_peak = ui_spk_peak.max(amp);
                        } else if speaker_on && want_stream {
                            usb_proc.pop_speaker(avail, &mut usb_spk_buf);
                        }

                        if usb_haptic_left > 0 {
                            let n = avail.min(usb_haptic_left);
                            let amp = (0.45 * cfg.haptics_intensity).clamp(0.05, 1.0);
                            for _ in 0..n {
                                let t = haptic_sample_idx as f32 / out_sr as f32;
                                let s = amp * (std::f32::consts::TAU * 65.0 * t).sin();
                                usb_hap_buf.push([s, s]);
                                haptic_sample_idx += 1;
                            }
                            usb_haptic_left -= n;
                            ui_hap_l = ui_hap_l.max(amp);
                            ui_hap_r = ui_hap_r.max(amp);
                        } else if haptics_on && want_stream {
                            usb_proc.pop_haptics(avail, &mut usb_hap_buf);
                        }

                        let write_n = usb_spk_buf.len().max(usb_hap_buf.len());
                        if write_n > 0 {
                            let send_at = Instant::now();
                            if let Some(prev) = prev_send {
                                let dt = send_at.duration_since(prev).as_micros();
                                stat_dt_sum_us += dt;
                                stat_dt_max_us = stat_dt_max_us.max(dt);
                                stat_dt_count += 1;
                            }
                            prev_send = Some(send_at);

                            if u.write_frames(write_n, &usb_spk_buf, &usb_hap_buf).is_ok() {
                                stat_sent += 1;
                                active_mode = "USB 4ch";
                            } else {
                                total_failed += 1;
                                usb_out = None;
                            }
                        } else {
                            active_mode = "USB Idle";
                        }
                    }
                    Ok(_) => {}
                    Err(_) => {
                        total_failed += 1;
                        usb_out = None;
                    }
                }
            } else {
                active_mode = "USB Wait";
            }

            ui_spk_peak *= 0.90;
            ui_hap_l *= 0.88;
            ui_hap_r *= 0.88;

            if stat_window.elapsed() >= Duration::from_millis(250) {
                let secs = stat_window.elapsed().as_secs_f32().max(0.001);
                let pps = stat_sent as f32 / secs;
                let avg_ms = if stat_dt_count > 0 {
                    (stat_dt_sum_us as f64 / stat_dt_count as f64 / 1000.0) as f32
                } else {
                    0.0
                };
                let max_ms = stat_dt_max_us as f32 / 1000.0;
                stat_window = Instant::now();
                stat_sent = 0;
                stat_dt_sum_us = 0;
                stat_dt_max_us = 0;
                stat_dt_count = 0;

                let status_message = if self_loop {
                    "Pick a different Audio Source (cannot clone DualSense to itself)".to_string()
                } else if usb_out.is_none() {
                    "Waiting for 4-channel DualSense USB audio endpoint...".to_string()
                } else if let Some(err) = cap_err {
                    err
                } else if jack_muted && cfg.speaker_enabled {
                    "Speaker auto-muted (3.5 mm headphones plugged into controller)".to_string()
                } else {
                    format!(
                        "USB 4ch streaming from {}",
                        if cap_name.is_empty() { "device" } else { &cap_name }
                    )
                };

                let mut t = shared
                    .telemetry
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                t.streaming = want_stream;
                t.controller = ctrl_status;
                t.capture_name = cap_name;
                t.capture_rate = cap_sr;
                t.capture_channels = cap_ch;
                t.output_rate = out_sr;
                t.speaker_peak = ui_spk_peak;
                t.haptic_peak_l = ui_hap_l;
                t.haptic_peak_r = ui_hap_r;
                t.packets_per_sec = pps;
                t.avg_interval_ms = avg_ms;
                t.max_interval_ms = max_ms;
                t.write_failures = total_failed;
                t.active_mode = active_mode;
                t.status_message = status_message;
            }
            continue;
        }

        // === Bluetooth path: pace strictly at 512 / 48_000 s (10.666667 ms) ===
        let now = Instant::now();
        if next_tick > now {
            let rem = next_tick - now;
            if rem > Duration::from_millis(1) {
                std::thread::sleep(rem - Duration::from_millis(1));
            }
            while Instant::now() < next_tick {
                std::hint::spin_loop();
            }
        } else if now - next_tick > period * 4 {
            next_tick = now;
        }
        next_tick += period;

        // Pull captured audio into DSP processors.
        let mut cap_sr = 48_000u32;
        let mut cap_ch = 2u16;
        let mut cap_name = String::new();
        let mut cap_err = None;
        if let Some(cap) = &capture {
            cap_sr = cap.sample_rate().max(8_000);
            cap_ch = cap.channels();
            cap_name = cap.active_name();
            cap_err = cap.last_error();
            spk_proc.set_sample_rate(cap_sr);
            hap_proc.configure(cap_sr, cfg.haptics_cutoff_hz);
            cap.drain_frames(&mut drained);
            if !drained.is_empty() {
                if speaker_on && want_stream {
                    let p = spk_proc.push_stereo(&drained, cfg.speaker_highpass, cfg.speaker_volume);
                    ui_spk_peak = ui_spk_peak.max(p);
                }
                if haptics_on && want_stream {
                    hap_proc.push_stereo(&drained, cfg.haptics_intensity);
                }
            }
        }

        // Produce speaker frame (either live loopback or 440 Hz test tone).
        let mut send_speaker = false;
        if test_tone {
            let prev = shared.test_tone_ticks.fetch_sub(1, Ordering::AcqRel);
            if prev > 0 {
                let amp = (0.35 * cfg.speaker_volume).clamp(0.05, 1.0);
                for s in &mut opus_pcm {
                    let t = tone_sample_idx as f32 / 45_000.0;
                    *s = amp * (std::f32::consts::TAU * 440.0 * t).sin();
                    tone_sample_idx += 1;
                }
                ui_spk_peak = ui_spk_peak.max(amp);
                send_speaker = true;
                tail_left = SILENCE_TAIL_TICKS;
            }
        } else if speaker_on && spk_proc.pop_opus_frame(&mut opus_pcm) {
            let peak = opus_pcm.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            ui_spk_peak = ui_spk_peak.max(peak);
            if peak > SPEAKER_ACTIVE_THRESHOLD {
                send_speaker = true;
                tail_left = SILENCE_TAIL_TICKS;
            } else if tail_left > 0 {
                tail_left -= 1;
                send_speaker = true;
            }
        } else if speaker_on && tail_left > 0 {
            opus_pcm.fill(0.0);
            tail_left -= 1;
            send_speaker = true;
        }

        // Produce haptics block (either live bass extraction or 65 Hz test pulse).
        let mut has_haptics = false;
        if test_haptic {
            let prev = shared.test_haptic_ticks.fetch_sub(1, Ordering::AcqRel);
            if prev > 0 {
                let amp = (0.45 * cfg.haptics_intensity).clamp(0.05, 1.0);
                for pair in haptics_pcm.chunks_exact_mut(2) {
                    let t = haptic_sample_idx as f32 / 3_000.0;
                    let v = (amp * 127.0 * (std::f32::consts::TAU * 65.0 * t).sin()).round() as i8;
                    pair[0] = v;
                    pair[1] = v;
                    haptic_sample_idx += 1;
                }
                ui_hap_l = ui_hap_l.max(amp);
                ui_hap_r = ui_hap_r.max(amp);
                has_haptics = true;
            }
        } else if haptics_on {
            if let Some((pl, pr)) = hap_proc.pop_block(&mut haptics_pcm) {
                ui_hap_l = ui_hap_l.max(pl);
                ui_hap_r = ui_hap_r.max(pr);
                has_haptics = haptics_pcm
                    .iter()
                    .any(|&s| s.unsigned_abs() > HAPTICS_ACTIVE_THRESHOLD as u8);
            }
        }

        ui_spk_peak *= 0.90;
        ui_hap_l *= 0.88;
        ui_hap_r *= 0.88;

        let report_opt = if send_speaker {
            if let Some(enc) = encoder.as_mut() {
                if let Ok(len) = enc.encode_float(&opus_pcm, OPUS_FRAME_SAMPLES, &mut opus_buf) {
                    encoder_dirty = true;
                    let hap_opt = if has_haptics {
                        Some(&haptics_pcm)
                    } else {
                        None
                    };
                    active_mode = "0x35";
                    Some(build_0x35_audio(counter, hap_opt, &opus_buf[..len], dev.output_len()))
                } else {
                    None
                }
            } else {
                None
            }
        } else if has_haptics {
            if encoder_dirty {
                if let Some(enc) = encoder.as_mut() {
                    let _ = enc.reset_state();
                }
                encoder_dirty = false;
            }
            active_mode = "0x32";
            Some(build_0x32_haptics(counter, &haptics_pcm, dev.output_len()))
        } else {
            if encoder_dirty {
                if let Some(enc) = encoder.as_mut() {
                    let _ = enc.reset_state();
                }
                encoder_dirty = false;
            }
            active_mode = "Standby";
            None
        };

        if let Some(report) = report_opt {
            let send_at = Instant::now();
            if let Some(prev) = prev_send {
                let dt = send_at.duration_since(prev).as_micros();
                stat_dt_sum_us += dt;
                stat_dt_max_us = stat_dt_max_us.max(dt);
                stat_dt_count += 1;
            }
            prev_send = Some(send_at);

            if dev.send(&report) {
                stat_sent += 1;
            } else {
                total_failed += 1;
            }
            counter = counter.wrapping_add(1);
        } else {
            prev_send = None;
        }

        if stat_window.elapsed() >= Duration::from_millis(250) {
            let secs = stat_window.elapsed().as_secs_f32().max(0.001);
            let pps = stat_sent as f32 / secs;
            let avg_ms = if stat_dt_count > 0 {
                (stat_dt_sum_us as f64 / stat_dt_count as f64 / 1000.0) as f32
            } else {
                0.0
            };
            let max_ms = stat_dt_max_us as f32 / 1000.0;
            stat_window = Instant::now();
            stat_sent = 0;
            stat_dt_sum_us = 0;
            stat_dt_max_us = 0;
            stat_dt_count = 0;

            let status_message = if let Some(err) = cap_err {
                err
            } else if jack_muted && cfg.speaker_enabled {
                "Speaker auto-muted (3.5 mm headphones plugged into controller)".to_string()
            } else if encoder.is_none() {
                "Opus encoder unavailable (haptics only)".to_string()
            } else {
                format!(
                    "BT streaming from {}",
                    if cap_name.is_empty() { "device" } else { &cap_name }
                )
            };

            let mut t = shared
                .telemetry
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            t.streaming = want_stream;
            t.controller = ctrl_status;
            t.capture_name = cap_name;
            t.capture_rate = cap_sr;
            t.capture_channels = cap_ch;
            t.output_rate = 45_000;
            t.speaker_peak = ui_spk_peak;
            t.haptic_peak_l = ui_hap_l;
            t.haptic_peak_r = ui_hap_r;
            t.packets_per_sec = pps;
            t.avg_interval_ms = avg_ms;
            t.max_interval_ms = max_ms;
            t.write_failures = total_failed;
            t.active_mode = active_mode;
            t.status_message = status_message;
        }
    }

    // Always restore Jack path on exit so the controller isn't left routed to speaker.
    if let Some(dev) = &controller {
        let restore = build_control_report(
            dev.transport(),
            AudioPath::Jack,
            cfg.hw_speaker_volume,
            cfg.speaker_preamp,
            false,
            dev.output_len(),
        );
        let _ = dev.send(&restore);
    }

    if uninit_com {
        unsafe { CoUninitialize() };
    }
}
