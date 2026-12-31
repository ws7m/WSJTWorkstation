//! Single-window FT8/FT4 workstation. Receive only so far.

mod bands;
mod message;
mod period;
mod receiver;
mod settings;
mod spectrum;
mod ui;

use eframe::egui;

fn main() -> eframe::Result {
    // "--screenshot <seconds> <file.png>" saves a picture of the window, then quits.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let screenshot = match args.as_slice() {
        [flag, seconds, file] if flag == "--screenshot" => seconds.parse().ok().map(|s| (s, file.into())),
        _ => None,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1100.0, 750.0]).with_min_inner_size([760.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native("Workstation", options, Box::new(|cc| Ok(Box::new(ui::App::new(cc, screenshot)))))
}
