//! FlexRadio network control (SmartSDR TCP API) and DAX audio streams.

mod audio;
mod radio;
mod vita;

pub use audio::Halver;
pub use radio::{AudioSocket, Radio, Slice, State, discover, parse_fields};
pub use vita::{AudioPacket, FRAMES_PER_PACKET, audio_packet, parse_audio, parse_meters};

/// DAX audio sample rate.
pub const DAX_RATE: u32 = 24_000;
