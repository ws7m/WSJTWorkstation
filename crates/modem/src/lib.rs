//! Digital modes: decoding and encoding through the WSJT-X helper program,
//! and turning the resulting tones into transmit audio.

mod helper;
mod synth;

pub use helper::{Decode, DecodeRequest, Encoded, Helper};
pub use synth::{mix, synthesize};

/// Sample rate the decoders require.
pub const DECODE_RATE: u32 = 12_000;

/// WSJT-X counts received audio in steps of this many samples (0.288 s).
pub const STAGE_SAMPLES: usize = 3456;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    Ft8,
    Ft4,
    Wspr,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Ft8 => "FT8",
            Mode::Ft4 => "FT4",
            Mode::Wspr => "WSPR",
        }
    }

    /// Length of one transmit/receive period in milliseconds.
    pub fn period_ms(self) -> u32 {
        match self {
            Mode::Ft8 => 15_000,
            Mode::Ft4 => 7_500,
            Mode::Wspr => 120_000,
        }
    }

    /// When to run the decoder within a period, in steps of [`STAGE_SAMPLES`].
    /// FT8 decodes early twice so there is time to reply. WSPR uses its own program.
    pub fn decode_stages(self) -> &'static [u32] {
        match self {
            Mode::Ft8 => &[41, 47, 50],
            Mode::Ft4 => &[21],
            Mode::Wspr => &[],
        }
    }

    /// Spacing between adjacent tones, equal to the symbol rate.
    pub fn tone_spacing_hz(self) -> f64 {
        1.0 / self.symbol_seconds()
    }

    fn symbol_seconds(self) -> f64 {
        match self {
            Mode::Ft8 => 0.16,
            Mode::Ft4 => 0.048,
            Mode::Wspr => 8192.0 / 12_000.0,
        }
    }
}
