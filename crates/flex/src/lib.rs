//! FlexRadio network control (SmartSDR TCP API) and DAX audio streams.

mod audio;
mod guard;
mod radio;
mod vita;

pub use audio::Halver;
pub use guard::{run as run_guard, run_if_guard, start as start_guard};
pub use radio::{AudioSocket, Radio, Slice, State, discover, parse_fields};
pub use vita::{AudioPacket, FRAMES_PER_PACKET, audio_packet, parse_audio, parse_meters};

/// The radio's port for audio packets.
const AUDIO_PORT: u16 = 4991;

/// DAX audio sample rate.
pub const DAX_RATE: u32 = 24_000;
