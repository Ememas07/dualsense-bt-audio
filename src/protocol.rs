//! Pure Sony DualSense Bluetooth HID audio and haptics protocol framing.
//!
//! Hardware notes verified on a physical DualSense (VID `0x054C`, PID `0x0CE6`):
//! - Report `0x31` (78 B protocol body) carries state, audio routing, speaker
//!   volume, preamp gain, and rumble/haptics mode flags.
//! - Report `0x32` (142 B protocol body) carries `0x91` sync + `0x92` 3 kHz
//!   stereo signed 8-bit PCM haptics (32 stereo frames = 64 bytes).
//! - Report `0x35` (334 B protocol body) multiplexes `0x91` sync, optional
//!   `0x92` haptics, and `0x93` Opus speaker frame (48 kHz mono,
//!   `RestrictedLowDelay` / CELT, 160 kbps hard CBR, 480 samples = 200 bytes).
//! - Every Bluetooth output report ends with a little-endian IEEE 802.3 CRC-32
//!   seeded with `0xA2`, computed over the protocol body (excluding trailing
//!   zeros added to satisfy Windows `bthhid.sys` output report padding, 547 B).
//! - The controller clocks one report every `512 / 48_000 s` (`10.666667 ms`),
//!   playing 480 Opus samples over that period (effective rate `45_000 Hz`).

pub const SONY_VID: u16 = 0x054C;
pub const DUALSENSE_PID: u16 = 0x0CE6;
pub const DUALSENSE_EDGE_PID: u16 = 0x0DF2;

pub const HAPTICS_FRAMES: usize = 32;
pub const HAPTICS_SAMPLES: usize = HAPTICS_FRAMES * 2;
pub const OPUS_FRAME_SAMPLES: usize = 480;
pub const OPUS_BITRATE_BPS: i32 = 160_000;
pub const OPUS_ENCODE_RATE: u32 = 48_000;

/// Effective speaker DAC playback rate over Bluetooth (`48_000 * 480 / 512`).
pub const BT_EFFECTIVE_SPEAKER_RATE: f64 = 45_000.0;
/// Voice-coil haptic PCM rate over Bluetooth (`32 frames / 10.666667 ms`).
pub const BT_HAPTICS_RATE: f64 = 3_000.0;
/// Exact Bluetooth tick duration in nanoseconds (`512 / 48_000 s`).
pub const BT_TICK_NS: u64 = 10_666_667;

const REPORT_0X02_MIN_LEN: usize = 48;
const REPORT_0X31_LEN: usize = 78;
const REPORT_0X32_LEN: usize = 142;
const REPORT_0X35_LEN: usize = 334;

/// Transport link used to talk to the connected DualSense controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Usb,
    Bluetooth,
}

/// Target audio path on the DualSense controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPath {
    Speaker,
    Jack,
}

/// Live snapshot of the connected DualSense controller (USB or Bluetooth).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ControllerStatus {
    pub connected: bool,
    pub is_bluetooth: bool,
    pub model_name: String,
    pub battery_percent: u8,
    pub charging: bool,
    pub headphones_plugged: bool,
    pub input_len: usize,
    pub output_len: usize,
}

/// Standard IEEE 802.3 CRC-32 with Sony's Bluetooth output report seed byte (`0xA2`).
pub fn crc32_bt(report_body: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in std::iter::once(&0xA2u8).chain(report_body.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// Builds a wired USB DualSense `0x02` control report configuring audio path,
/// speaker hardware volume (`0..=255`), speaker preamp (`0..=7`), and haptics mode.
pub fn build_0x02_control(
    path: AudioPath,
    speaker_volume: u8,
    preamp: u8,
    haptics_mode: bool,
    output_len: usize,
) -> Vec<u8> {
    const COMMON: usize = 1;
    const AUDIO_CONTROL_ENABLE: u8 = 0x80;
    const SPEAKER_VOLUME_ENABLE: u8 = 0x20;
    const AUDIO_CONTROL2_ENABLE: u8 = 0x80;
    const SPEAKER_OUTPUT_PATH: u8 = 3 << 4;

    let mut r = vec![0u8; output_len.max(REPORT_0X02_MIN_LEN)];
    r[0] = 0x02;
    r[COMMON] = if haptics_mode { 0x00 } else { 0x03 };
    r[COMMON] |= AUDIO_CONTROL_ENABLE;

    match path {
        AudioPath::Speaker => {
            r[COMMON] |= SPEAKER_VOLUME_ENABLE;
            r[COMMON + 5] = speaker_volume;
            r[COMMON + 7] = SPEAKER_OUTPUT_PATH;
            r[COMMON + 1] |= AUDIO_CONTROL2_ENABLE;
            r[COMMON + 37] = preamp.min(0x07);
        }
        AudioPath::Jack => {
            r[COMMON + 7] = 0x00;
        }
    }
    r
}

/// Builds a Bluetooth DualSense `0x31` control report configuring audio path,
/// speaker hardware volume (`0..=255`), speaker preamp (`0..=7`), and haptics mode.
pub fn build_0x31_control(
    path: AudioPath,
    speaker_volume: u8,
    preamp: u8,
    haptics_mode: bool,
    output_len: usize,
) -> Vec<u8> {
    const COMMON: usize = 3;
    const AUDIO_CONTROL_ENABLE: u8 = 0x80;
    const SPEAKER_VOLUME_ENABLE: u8 = 0x20;
    const AUDIO_CONTROL2_ENABLE: u8 = 0x80;
    const SPEAKER_OUTPUT_PATH: u8 = 3 << 4;

    let mut r = vec![0u8; REPORT_0X31_LEN];
    r[0] = 0x31;
    r[1] = 0x00;
    r[2] = 0x10;
    r[COMMON] = if haptics_mode { 0x00 } else { 0x03 };
    r[COMMON] |= AUDIO_CONTROL_ENABLE;

    match path {
        AudioPath::Speaker => {
            r[COMMON] |= SPEAKER_VOLUME_ENABLE;
            r[COMMON + 5] = speaker_volume;
            r[COMMON + 7] = SPEAKER_OUTPUT_PATH;
            r[COMMON + 1] |= AUDIO_CONTROL2_ENABLE;
            r[COMMON + 37] = preamp.min(0x07);
        }
        AudioPath::Jack => {
            r[COMMON + 7] = 0x00;
        }
    }

    let crc = crc32_bt(&r[..REPORT_0X31_LEN - 4]);
    r[REPORT_0X31_LEN - 4..REPORT_0X31_LEN].copy_from_slice(&crc.to_le_bytes());
    r.resize(output_len.max(REPORT_0X31_LEN), 0);
    r
}

/// Builds a Bluetooth DualSense `0x32` haptics-only output report (142 B protocol body).
pub fn build_0x32_haptics(
    counter: u8,
    samples: &[i8; HAPTICS_SAMPLES],
    output_len: usize,
) -> Vec<u8> {
    let mut r = vec![0u8; REPORT_0X32_LEN];
    r[0] = 0x32;
    r[1] = counter << 4;
    r[2..11].copy_from_slice(&[0x91, 7, 0xFE, 0, 0, 0, 0, 0xFF, counter]);
    r[11] = 0x92;
    r[12] = HAPTICS_SAMPLES as u8;
    for (dst, &s) in r[13..13 + HAPTICS_SAMPLES].iter_mut().zip(samples) {
        *dst = s as u8;
    }
    let crc = crc32_bt(&r[..REPORT_0X32_LEN - 4]);
    r[REPORT_0X32_LEN - 4..REPORT_0X32_LEN].copy_from_slice(&crc.to_le_bytes());
    r.resize(output_len.max(REPORT_0X32_LEN), 0);
    r
}

/// Builds a Bluetooth DualSense `0x35` speaker/haptics output report (334 B protocol body).
pub fn build_0x35_audio(
    counter: u8,
    haptics: Option<&[i8; HAPTICS_SAMPLES]>,
    opus: &[u8],
    output_len: usize,
) -> Vec<u8> {
    let mut r = vec![0u8; REPORT_0X35_LEN];
    r[0] = 0x35;
    r[1] = counter << 4;
    let mut pos = 2;
    r[pos..pos + 9].copy_from_slice(&[0x91, 7, 0xFE, 0, 0, 0, 0, 0xFF, counter]);
    pos += 9;

    if let Some(samples) = haptics {
        r[pos] = 0x92;
        r[pos + 1] = HAPTICS_SAMPLES as u8;
        pos += 2;
        for &s in samples {
            r[pos] = s as u8;
            pos += 1;
        }
    }

    if !opus.is_empty() {
        let len = u8::try_from(opus.len()).expect("Opus frame length must fit in u8");
        r[pos] = 0x93;
        r[pos + 1] = len;
        pos += 2;
        r[pos..pos + opus.len()].copy_from_slice(opus);
        pos += opus.len();
    }

    assert!(
        pos <= REPORT_0X35_LEN - 4,
        "TLV payload ({pos} B) exceeds 0x35 body"
    );

    let crc = crc32_bt(&r[..REPORT_0X35_LEN - 4]);
    r[REPORT_0X35_LEN - 4..REPORT_0X35_LEN].copy_from_slice(&crc.to_le_bytes());
    r.resize(output_len.max(REPORT_0X35_LEN), 0);
    r
}

fn decode_battery(power: u8) -> (u8, bool) {
    let level = power & 0x0F;
    let state = (power >> 4) & 0x0F;
    let percent = match state {
        0x00 | 0x01 => (level.min(9) * 10 + 5).min(100),
        0x02 => 100,
        _ => (level.min(10) * 10).min(100),
    };
    let charging = state == 0x01 || state == 0x02;
    (percent, charging)
}

/// Extracts `(battery_percent, charging, headphones_plugged)` from a wired USB `0x01` input report.
pub fn parse_0x01_status(report: &[u8]) -> Option<(u8, bool, bool)> {
    if report.first() != Some(&0x01) || report.len() < 55 {
        return None;
    }
    let (percent, charging) = decode_battery(report[53]);
    let headphones_plugged = (report[54] & 0x01) != 0;
    Some((percent, charging, headphones_plugged))
}

/// Extracts `(battery_percent, charging, headphones_plugged)` from a BT `0x31` input report.
pub fn parse_0x31_status(report: &[u8]) -> Option<(u8, bool, bool)> {
    if report.first() != Some(&0x31) || report.len() < 56 {
        return None;
    }
    let (percent, charging) = decode_battery(report[54]);
    let headphones_plugged = (report[55] & 0x01) != 0;
    Some((percent, charging, headphones_plugged))
}

/// Extracts `(battery_percent, charging, headphones_plugged)` for the given transport.
pub fn parse_input_status(report: &[u8], transport: Transport) -> Option<(u8, bool, bool)> {
    match transport {
        Transport::Usb => parse_0x01_status(report),
        Transport::Bluetooth => parse_0x31_status(report),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_0x31_sets_offsets_crc_and_padding() {
        let spk = build_0x31_control(AudioPath::Speaker, 0x64, 2, true, 547);
        assert_eq!(spk.len(), 547);
        assert_eq!(spk[0], 0x31);
        assert_eq!(spk[2], 0x10);
        assert_eq!(spk[3], 0xA0); // 0x80 audio ctrl + 0x20 speaker vol, rumble bits cleared
        assert_eq!(spk[4], 0x80); // audio ctrl 2
        assert_eq!(spk[8], 0x64); // hardware volume
        assert_eq!(spk[10], 0x30); // speaker path
        assert_eq!(spk[40], 0x02); // preamp
        assert_eq!(&spk[74..78], &crc32_bt(&spk[..74]).to_le_bytes());
        assert!(spk[78..].iter().all(|&b| b == 0));

        let jack = build_0x31_control(AudioPath::Jack, 0x64, 2, false, 547);
        assert_eq!(jack[3], 0x83);
        assert_eq!(jack[10], 0x00);
        assert_eq!(&jack[74..78], &crc32_bt(&jack[..74]).to_le_bytes());

        let max_spk = build_0x31_control(AudioPath::Speaker, 0xFF, 7, true, 547);
        assert_eq!(max_spk[8], 0xFF);
        assert_eq!(max_spk[40], 0x07);
        assert_eq!(&max_spk[74..78], &crc32_bt(&max_spk[..74]).to_le_bytes());
    }

    #[test]
    fn control_0x02_usb_sets_offsets_without_crc() {
        let spk = build_0x02_control(AudioPath::Speaker, 0xFF, 7, true, 48);
        assert_eq!(spk.len(), 48);
        assert_eq!(spk[0], 0x02);
        assert_eq!(spk[1], 0xA0); // 0x80 audio ctrl + 0x20 speaker vol, rumble bits cleared
        assert_eq!(spk[2], 0x80); // audio ctrl 2
        assert_eq!(spk[6], 0xFF); // hardware volume
        assert_eq!(spk[8], 0x30); // speaker path
        assert_eq!(spk[38], 0x07); // preamp

        let jack = build_0x02_control(AudioPath::Jack, 0x64, 2, false, 48);
        assert_eq!(jack[0], 0x02);
        assert_eq!(jack[1], 0x83);
        assert_eq!(jack[8], 0x00);
    }

    #[test]
    fn haptics_0x32_and_audio_0x35_pack_tlvs_and_crc() {
        let mut haptics = [0i8; HAPTICS_SAMPLES];
        haptics[0] = 42;
        haptics[63] = -19;

        let r32 = build_0x32_haptics(5, &haptics, 547);
        assert_eq!(r32.len(), 547);
        assert_eq!(r32[0], 0x32);
        assert_eq!(r32[1], 5 << 4);
        assert_eq!(&r32[2..11], &[0x91, 7, 0xFE, 0, 0, 0, 0, 0xFF, 5]);
        assert_eq!(r32[11], 0x92);
        assert_eq!(r32[12], 64);
        assert_eq!(r32[13], 42);
        assert_eq!(r32[76], (-19i8) as u8);
        assert_eq!(&r32[138..142], &crc32_bt(&r32[..138]).to_le_bytes());
        assert!(r32[142..].iter().all(|&b| b == 0));

        let opus: Vec<u8> = (0..200u8).collect();
        let r35_spk = build_0x35_audio(0x0B, None, &opus, 547);
        assert_eq!(r35_spk.len(), 547);
        assert_eq!(r35_spk[0], 0x35);
        assert_eq!(r35_spk[1], 0xB0);
        assert_eq!(r35_spk[11], 0x93);
        assert_eq!(r35_spk[12], 200);
        assert_eq!(&r35_spk[13..213], opus.as_slice());
        assert_eq!(&r35_spk[330..334], &crc32_bt(&r35_spk[..330]).to_le_bytes());
        assert!(r35_spk[334..].iter().all(|&b| b == 0));

        let r35_both = build_0x35_audio(0x03, Some(&haptics), &opus, 547);
        assert_eq!(r35_both[11], 0x92);
        assert_eq!(r35_both[12], 64);
        assert_eq!(r35_both[13], 42);
        assert_eq!(r35_both[77], 0x93);
        assert_eq!(r35_both[78], 200);
        assert_eq!(&r35_both[79..279], opus.as_slice());
        assert_eq!(&r35_both[330..334], &crc32_bt(&r35_both[..330]).to_le_bytes());
        assert!(r35_both[334..].iter().all(|&b| b == 0));
    }

    #[test]
    fn parses_0x31_battery_and_headphone_jack() {
        let mut r = vec![0u8; 78];
        r[0] = 0x31;
        r[54] = 0x07; // discharging, level 7 -> 75%
        r[55] = 0x01; // headphones plugged in
        assert_eq!(parse_0x31_status(&r), Some((75, false, true)));

        r[54] = 0x15; // charging, level 5 -> 55%
        r[55] = 0x00;
        assert_eq!(parse_0x31_status(&r), Some((55, true, false)));

        r[54] = 0x20; // full
        assert_eq!(parse_0x31_status(&r), Some((100, true, false)));

        assert_eq!(parse_0x31_status(&[0x01; 64]), None);

        let mut usb = vec![0u8; 64];
        usb[0] = 0x01;
        usb[53] = 0x18; // charging, level 8 -> 85%
        usb[54] = 0x01; // headphones plugged in
        assert_eq!(parse_0x01_status(&usb), Some((85, true, true)));
        assert_eq!(parse_input_status(&usb, Transport::Usb), Some((85, true, true)));
        assert_eq!(parse_input_status(&usb, Transport::Bluetooth), None);
        assert_eq!(parse_0x01_status(&r), None);
    }
}
