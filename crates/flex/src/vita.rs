//! VITA-49 packets carrying DAX audio.

/// Full-quality DAX audio: 32-bit float stereo.
const CLASS_FLOAT_STEREO: u16 = 0x03E3;
/// Reduced-bandwidth DAX audio: 16-bit mono.
const CLASS_INT_MONO: u16 = 0x0123;
/// Meter readings.
const CLASS_METERS: u16 = 0x8002;
const FLEX_OUI: u32 = 0x001C_2D;
const FLEX_INFO_CLASS: u16 = 0x534C;

/// Stereo sample pairs in each transmit packet.
pub const FRAMES_PER_PACKET: usize = 128;

#[derive(Debug, PartialEq)]
pub struct AudioPacket {
    pub stream: u32,
    /// Counts 0 to 15 and wraps; a jump means lost packets.
    pub sequence: u8,
    /// Mono audio (left channel; DAX sends the same audio on both).
    pub samples: Vec<f32>,
}

/// Read a DAX audio packet. Returns None for any other kind of packet.
pub fn parse_audio(p: &[u8]) -> Option<AudioPacket> {
    let word = |i: usize| Some(u32::from_be_bytes(p.get(i * 4..i * 4 + 4)?.try_into().ok()?));
    let head = word(0)?;
    let packet_type = head >> 28;
    let has_class = head & 0x0800_0000 != 0;
    let has_trailer = head & 0x0400_0000 != 0;
    if !matches!(packet_type, 1 | 3) || !has_class {
        return None; // not data with a stream ID and class
    }
    let stream = word(1)?;
    if word(2)? & 0x00FF_FFFF != FLEX_OUI {
        return None;
    }
    let class = word(3)? as u16;
    let mut start = 4;
    if head >> 22 & 3 != 0 {
        start += 1; // whole-second timestamp
    }
    if head >> 20 & 3 != 0 {
        start += 2; // fractional timestamp
    }
    let end = (head & 0xFFFF) as usize - usize::from(has_trailer);
    let body = p.get(start * 4..end * 4)?;
    let samples = match class {
        CLASS_FLOAT_STEREO => {
            body.chunks_exact(8).map(|c| f32::from_be_bytes([c[0], c[1], c[2], c[3]])).collect()
        }
        CLASS_INT_MONO => {
            body.chunks_exact(2).map(|c| f32::from(i16::from_be_bytes([c[0], c[1]])) / 32768.0).collect()
        }
        _ => return None,
    };
    Some(AudioPacket { stream, sequence: (head >> 16 & 15) as u8, samples })
}

/// Read a meter packet as (meter number, value) pairs, or None for any other
/// kind of packet. The scale is right for meters in dB, dBm, dBFS and SWR only.
pub fn parse_meters(p: &[u8]) -> Option<Vec<(u16, f32)>> {
    let half = |i: usize| Some(u16::from_be_bytes([*p.get(i)?, *p.get(i + 1)?]));
    if half(12)? != FLEX_INFO_CLASS || half(14)? != CLASS_METERS {
        return None;
    }
    let body = p.get(28..usize::from(half(2)?) * 4)?;
    Some(
        body.chunks_exact(4)
            .map(|c| (u16::from_be_bytes([c[0], c[1]]), f32::from(i16::from_be_bytes([c[2], c[3]])) / 128.0))
            .collect(),
    )
}

/// Build a full-quality transmit packet from mono audio.
pub fn audio_packet(stream: u32, sequence: u8, samples: &[f32]) -> Vec<u8> {
    let words = 7 + samples.len() * 2;
    let head = 0x1 << 28 | 0x0800_0000 | 0x3 << 22 | 0x1 << 20 | u32::from(sequence & 15) << 16 | words as u32;
    let mut p = Vec::with_capacity(words * 4);
    let class = u32::from(FLEX_INFO_CLASS) << 16 | u32::from(CLASS_FLOAT_STEREO);
    for w in [head, stream, FLEX_OUI, class, 0, 0, 0] {
        p.extend(w.to_be_bytes());
    }
    for s in samples {
        p.extend(s.to_be_bytes());
        p.extend(s.to_be_bytes());
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_survives_a_round_trip() {
        let samples: Vec<f32> = (0..FRAMES_PER_PACKET).map(|i| i as f32 / 200.0 - 0.3).collect();
        let p = audio_packet(0x8400_0001, 21, &samples);
        assert_eq!(p.len(), 28 + 1024);
        assert_eq!(parse_audio(&p), Some(AudioPacket { stream: 0x8400_0001, sequence: 5, samples }));
    }

    #[test]
    fn reads_meters() {
        let mut p = audio_packet(1, 0, &[0.0]);
        p[14..16].copy_from_slice(&CLASS_METERS.to_be_bytes());
        p[28..36].copy_from_slice(&[0, 7, 0x12, 0x80, 0, 9, 0xFF, 0x80]);
        assert_eq!(parse_meters(&p), Some(vec![(7, 37.0), (9, -1.0)]));
        assert_eq!(parse_meters(&audio_packet(1, 0, &[0.0])), None);
        assert_eq!(parse_meters(&p[..30]), None);
    }

    #[test]
    fn rejects_damaged_or_foreign_packets() {
        let p = audio_packet(1, 0, &[0.5; 128]);
        assert_eq!(parse_audio(&p[..p.len() - 4]), None);
        assert_eq!(parse_audio(&p[..10]), None);
        assert_eq!(parse_audio(&[]), None);
        let mut other = p;
        other[15] ^= 1;
        assert_eq!(parse_audio(&other), None);
    }
}
