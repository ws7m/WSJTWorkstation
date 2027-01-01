//! Lists the sound devices. With a name, plays one second of silence to it.
use sound::{Direction, Output, devices};

fn main() {
    println!("To receive from: {:#?}", devices(Direction::In));
    println!("To send to: {:#?}", devices(Direction::Out));
    if let Some(name) = std::env::args().nth(1) {
        let mut out = Output::open(&name).expect("opened");
        out.play(&vec![0.0; out.rate as usize]);
        println!("{} Hz, {} samples to play", out.rate, out.waiting());
        std::thread::sleep(std::time::Duration::from_millis(1500));
        println!("{} left", out.waiting());
    }
}
