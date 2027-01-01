//! Send one made-up contact to a logging program. Delete it from the log afterward.
//!
//!   send_test_qso <address, such as 192.168.1.255> [port]

use std::time::Duration;
use std::{env, io, thread};

use logging::{Broadcaster, PORT, Qso, Utc};

fn main() -> io::Result<()> {
    let mut args = env::args().skip(1);
    let ip = args.next().and_then(|a| a.parse::<std::net::IpAddr>().ok()).ok_or_else(|| io::Error::other("give an IP address"))?;
    let port = args.next().map_or(Ok(PORT), |p| p.parse()).map_err(io::Error::other)?;
    let b = Broadcaster::new((ip, port).into(), "Workstation-Test")?;
    let now = Utc::now();
    b.heartbeat()?;
    thread::sleep(Duration::from_millis(500));
    b.logged(&Qso {
        call: "W1AW".into(),
        grid: "FN31".into(),
        mode: "FT8".into(),
        report_sent: "-10".into(),
        report_received: "-12".into(),
        start: now,
        end: now,
        freq_hz: 14_075_500,
        band: "20m".into(),
        my_call: "N0CALL".into(),
        my_grid: "AA00".into(),
        tx_power: "5".into(),
        comment: "TEST - DELETE ME".into(),
        my_park: String::new(),
    })?;
    b.close()?;
    println!("sent a test W1AW contact to {ip}:{port}");
    Ok(())
}
