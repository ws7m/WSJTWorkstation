//! Has a separate process unkey the radio if this program fails.

use std::io;
use std::net::SocketAddr;

use guard::Guard;

use crate::Radio;

const KIND: &str = "icom";

/// Start a guard for this radio. The program must call [`run_if_guard`] first
/// thing in `main`.
pub fn start_guard(radio: SocketAddr, civ: u8) -> io::Result<Guard> {
    Guard::start(KIND, &[radio.to_string(), civ.to_string()])
}

/// If this process was started as a guard, be one, and never return.
pub fn run_if_guard() {
    if let Some(args) = guard::arguments(KIND) {
        let ok = match &args[..] {
            [radio, civ] => radio.parse().ok().zip(civ.parse().ok()).is_some_and(|(r, c)| run_guard(r, c).is_ok()),
            _ => false,
        };
        std::process::exit(i32::from(!ok));
    }
}

/// The guard's work.
pub fn run_guard(radio: SocketAddr, civ: u8) -> io::Result<()> {
    Radio::open(radio, civ)?.transmitting()?; // make sure we can
    guard::run(|| unkey(radio, civ).map(|()| true))
}

/// Have the radio stop transmitting, over a connection of its own.
pub fn unkey(radio: SocketAddr, civ: u8) -> io::Result<()> {
    Radio::open(radio, civ)?.set_transmit(false)
}
