//! Single-window FT8/FT4 workstation.

mod bands;
mod period;
mod receiver;
mod rig;
mod save_dialog;
mod settings;
mod spectrum;
mod transmit;
mod ui;

#[cfg(test)]
mod simulation;

use eframe::egui;

/// Shown in the title.
const NAME: &str = concat!("WSJTWorkstation ", env!("CARGO_PKG_VERSION"));

/// macOS slows down programs whose window is hidden, which would upset the
/// timing of transmissions. Ask it not to.
#[cfg(target_os = "macos")]
fn stay_awake() {
    use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
    let options = NSActivityOptions::NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityOptions::NSActivityLatencyCritical;
    let reason = NSString::from_str("Receiving and transmitting on schedule");
    let activity = unsafe { NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, &reason) };
    std::mem::forget(activity); // lasts until the program ends
}

#[cfg(not(target_os = "macos"))]
fn stay_awake() {}

fn main() -> eframe::Result {
    flex::run_if_guard();
    icom::run_if_guard();
    stay_awake();
    // "--screenshot <seconds> <file.png>" saves a picture of the window, then quits.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let screenshot = match args.as_slice() {
        [flag, seconds, file] if flag == "--screenshot" => seconds.parse().ok().map(|s| (s, file.into())),
        _ => None,
    };
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../icon.png")).expect("the icon is valid");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(icon)
            .with_inner_size([1100.0, 750.0]).with_min_inner_size([800.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(NAME, options, Box::new(|cc| Ok(Box::new(ui::App::new(cc, screenshot)))))
}
