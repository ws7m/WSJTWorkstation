//! Has a separate process unkey the radio if this program fails.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use guard::Guard;

use crate::Radio;

const KIND: &str = "flex";

/// Start a guard for the radio at this command address. The program must call
/// [`run_if_guard`] first thing in `main`.
pub fn start(radio: SocketAddr) -> io::Result<Guard> {
    Guard::start(KIND, &[radio.to_string()])
}

/// If this process was started as a guard, be one, and never return.
pub fn run_if_guard() {
    if let Some(args) = guard::arguments(KIND) {
        let ok = args.first().and_then(|a| a.parse().ok()).is_some_and(|a| run(a).is_ok());
        std::process::exit(i32::from(!ok));
    }
}

/// The guard's work.
pub fn run(radio: SocketAddr) -> io::Result<()> {
    drop(Radio::connect_to(radio, crate::AUDIO_PORT)?); // make sure we can
    guard::run(|| {
        let mut radio = Radio::connect_to(radio, crate::AUDIO_PORT)?;
        radio.command("xmit 0")?;
        radio.poll_for(Duration::from_millis(300))?;
        Ok(radio.state.interlock.get("state").is_none_or(|s| s != "TRANSMITTING"))
    })
}
