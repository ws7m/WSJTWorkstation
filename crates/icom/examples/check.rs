//! Reads an Icom's settings, and changes nothing:
//!
//!   cargo run -p icom --example check 127.0.0.1:5001 94

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let (Some(to), Some(civ)) = (args.next().and_then(|a| a.parse().ok()), args.next().and_then(|a| u8::from_str_radix(&a, 16).ok())) else {
        println!("Give address:port and the CI-V address in hex");
        return Ok(());
    };
    let mut radio = icom::Radio::connect(to, civ)?;
    println!("{} Hz", radio.frequency()?);
    println!("{}", radio.mode()?.name());
    println!("Power: {:?}", radio.power());
    println!("Transmitting: {:?}", radio.transmitting());
    Ok(())
}
