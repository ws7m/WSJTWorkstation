//! Usual dial frequencies, from WSJT-X's default list.

use modem::Mode;

/// Band name, FT8 and FT4 dial frequency in Hz (0 if there is none).
pub const BANDS: &[(&str, u64, u64)] = &[
    ("160m", 1_840_000, 0),
    ("80m", 3_573_000, 3_575_000),
    ("60m", 5_357_000, 5_357_000),
    ("40m", 7_074_000, 7_047_500),
    ("30m", 10_136_000, 10_140_000),
    ("20m", 14_074_000, 14_080_000),
    ("17m", 18_100_000, 18_104_000),
    ("15m", 21_074_000, 21_140_000),
    ("12m", 24_915_000, 24_919_000),
    ("10m", 28_074_000, 28_180_000),
    ("6m", 50_313_000, 50_318_000),
];

pub fn usual_freq(band: &str, mode: Mode) -> Option<u64> {
    let (_, ft8, ft4) = BANDS.iter().find(|b| b.0 == band)?;
    Some(if mode == Mode::Ft4 { *ft4 } else { *ft8 }).filter(|f| *f > 0)
}

/// The band a frequency belongs to: the one with the nearest usual frequency,
/// if it is close.
pub fn band_of(freq_hz: u64) -> Option<&'static str> {
    BANDS
        .iter()
        .min_by_key(|b| b.1.abs_diff(freq_hz))
        .filter(|b| b.1.abs_diff(freq_hz) * 20 < b.1)
        .map(|b| b.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_bands() {
        for (name, ft8, ft4) in BANDS {
            assert_eq!(band_of(*ft8), Some(*name));
            assert!(*ft4 == 0 || band_of(*ft4) == Some(*name));
        }
        assert_eq!(band_of(14_077_500), Some("20m"));
        assert_eq!(band_of(9_000_000), None);
        assert_eq!(usual_freq("160m", Mode::Ft4), None);
    }
}
