//! The main window.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, TextureOptions, Vec2};
use modem::{Decode, Mode};

use crate::bands::{BANDS, band_of, usual_freq};
use crate::message::{Filter, Parsed, is_to, parse};
use crate::receiver::{self, Command, Event, now_ms};
use crate::settings::{Settings, valid_call, valid_grid};
use crate::spectrum::{BINS, MAX_HZ};

/// Waterfall rows kept: about 40 seconds.
const ROWS: usize = 240;
const MAX_LINES: usize = 3000;
const GREEN: Color32 = Color32::from_rgb(120, 220, 120);
const RED: Color32 = Color32::from_rgb(255, 110, 100);
const AMBER: Color32 = Color32::from_rgb(255, 190, 80);

struct Line {
    start_ms: u64,
    band: &'static str,
    decode: Decode,
    parsed: Parsed,
}

pub struct App {
    commands: Sender<Command>,
    events: Receiver<Event>,
    settings: Settings,
    /// Copy being edited while the settings window is open.
    editing: Option<Settings>,
    filter: Filter,
    lines: VecDeque<Line>,
    /// Newest first.
    rows: VecDeque<Vec<f32>>,
    /// Rows received so far, and that count at the start of each recent period.
    row_count: u64,
    period_marks: VecDeque<u64>,
    last_period: u64,
    texture: Option<egui::TextureHandle>,
    rows_changed: bool,
    rx_hz: u32,
    dial_hz: u64,
    radio_mode: String,
    link: Result<String, String>,
    notice: Option<(String, Instant)>,
    /// Typical time offset in the last full period.
    time_offset: Option<f32>,
    screenshot: Option<(f32, PathBuf)>,
    opened: Instant,
}

impl App {
    pub fn new(cc: &eframe::CreationContext, screenshot: Option<(f32, PathBuf)>) -> App {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let settings = Settings::load();
        let (commands, events) = receiver::start(cc.egui_ctx.clone(), settings.clone());
        App {
            commands,
            events,
            settings,
            editing: None,
            filter: Filter::default(),
            lines: VecDeque::new(),
            rows: VecDeque::new(),
            row_count: 0,
            period_marks: VecDeque::new(),
            last_period: 0,
            texture: None,
            rows_changed: false,
            rx_hz: 1500,
            dial_hz: 0,
            radio_mode: String::new(),
            link: Err("connecting".into()),
            notice: None,
            time_offset: None,
            screenshot,
            opened: Instant::now(),
        }
    }

    fn configure(&mut self) {
        let _ = self.commands.send(Command::Configure(self.settings.clone(), self.rx_hz));
    }

    fn set_rx(&mut self, hz: u32) {
        self.rx_hz = hz.clamp(200, MAX_HZ as u32);
        self.configure();
    }

    fn save(&mut self) {
        if let Err(e) = self.settings.save() {
            self.notify(format!("Could not save settings: {e}"));
        }
    }

    fn notify(&mut self, text: String) {
        self.notice = Some((text, Instant::now()));
    }

    fn read_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Connected { radio } => self.link = Ok(radio),
                Event::Disconnected { why } => self.link = Err(why),
                Event::Dial { hz, radio_mode } => (self.dial_hz, self.radio_mode) = (hz, radio_mode),
                Event::Row(row) => {
                    let period = now_ms() / u64::from(self.settings.mode.period_ms());
                    if period != self.last_period {
                        self.last_period = period;
                        self.period_marks.push_front(self.row_count);
                        self.period_marks.truncate(20);
                    }
                    self.row_count += 1;
                    self.rows.push_front(row);
                    self.rows.truncate(ROWS);
                    self.rows_changed = true;
                }
                Event::Decodes { start_ms, dial_hz, mode, last_pass, list } => {
                    let band = band_of(dial_hz).unwrap_or("");
                    for decode in list {
                        let parsed = parse(&decode.message);
                        self.lines.push_back(Line { start_ms, band, decode, parsed });
                    }
                    while self.lines.len() > MAX_LINES {
                        self.lines.pop_front();
                    }
                    if last_pass && mode == self.settings.mode {
                        let mut dt: Vec<f32> =
                            self.lines.iter().rev().take_while(|l| l.start_ms == start_ms).map(|l| l.decode.dt_s).collect();
                        dt.sort_by(f32::total_cmp);
                        // A few signals say more about their clocks than ours.
                        self.time_offset = (dt.len() >= 5).then(|| dt[dt.len() / 2]);
                    }
                }
                Event::FlexClient(id) => {
                    self.settings.flex_client_id = id;
                    self.save();
                }
                Event::Problem(text) => self.notify(text),
                Event::Spotted(n) => self.notify(format!("Sent {n} spots to PSK Reporter")),
            }
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let band = band_of(self.dial_hz);
            let mut chosen = None;
            ui.add_enabled_ui(self.link.is_ok(), |ui| {
                egui::ComboBox::from_id_salt("band").width(64.0).selected_text(band.unwrap_or("Band")).show_ui(ui, |ui| {
                    for (name, ..) in BANDS {
                        if let Some(hz) = usual_freq(name, self.settings.mode)
                            && ui.selectable_label(band == Some(name), format!("{name}  {:.3}", hz as f64 / 1e6)).clicked()
                        {
                            chosen = Some(hz);
                        }
                    }
                });
            });
            if self.dial_hz > 0 {
                ui.label(RichText::new(format!("{:.6} MHz", self.dial_hz as f64 / 1e6)).monospace().size(20.0).strong());
            }
            ui.separator();
            for mode in [Mode::Ft8, Mode::Ft4] {
                if ui.selectable_label(self.settings.mode == mode, mode.name()).clicked() && self.settings.mode != mode {
                    // Follow to the new mode's usual frequency only from the old one's.
                    let usual = |m| band.and_then(|b| usual_freq(b, m));
                    if usual(self.settings.mode) == Some(self.dial_hz) {
                        chosen = usual(mode);
                    }
                    self.settings.mode = mode;
                    self.time_offset = None;
                    self.configure();
                    self.save();
                }
            }
            if let Some(hz) = chosen {
                let _ = self.commands.send(Command::Tune(hz));
            }
            ui.separator();
            let now = now_ms();
            let s = now / 1000 % 86_400;
            ui.label(RichText::new(format!("{:02}:{:02}:{:02} UTC", s / 3600, s / 60 % 60, s % 60)).monospace().size(16.0));
            let period = u64::from(self.settings.mode.period_ms());
            let into = (now % period) as f32;
            ui.add(egui::ProgressBar::new(into / period as f32).desired_width(110.0).text(format!("{:.0} s", (into / 1000.0).floor())));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Settings").clicked() && self.editing.is_none() {
                    self.editing = Some(self.settings.clone());
                }
                match &self.link {
                    Ok(radio) => ui.colored_label(GREEN, radio),
                    Err(_) => ui.colored_label(RED, "No radio"),
                };
            });
        });
    }

    /// The most useful message right now, if any.
    fn warning(&self) -> Option<(Color32, String)> {
        if let Err(why) = &self.link {
            return Some((RED, format!("Not receiving: {why}. Trying again.")));
        }
        if let Some((text, _)) = self.notice.as_ref().filter(|n| n.1.elapsed() < Duration::from_secs(15)) {
            return Some((AMBER, text.clone()));
        }
        if !matches!(self.radio_mode.as_str(), "" | "DIGU") {
            return Some((AMBER, format!("The radio is in {}. Choose a band to switch it to DIGU.", self.radio_mode)));
        }
        if let Some(dt) = self.time_offset.filter(|dt| dt.abs() > 0.7) {
            return Some((AMBER, format!("Signals are {dt:+.1} s off. Check this computer's clock.")));
        }
        None
    }

    fn waterfall(&mut self, ui: &mut egui::Ui) {
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click());
        if self.rows_changed || self.texture.is_none() {
            self.rows_changed = false;
            let mut image = egui::ColorImage::new([BINS, ROWS], Color32::BLACK);
            for (y, row) in self.rows.iter().enumerate() {
                for (x, db) in row.iter().enumerate() {
                    image.pixels[y * BINS + x] = heat(db / 40.0);
                }
            }
            match &mut self.texture {
                Some(t) => t.set(image, TextureOptions::LINEAR),
                None => self.texture = Some(ui.ctx().load_texture("waterfall", image, TextureOptions::LINEAR)),
            }
        }
        let painter = ui.painter_at(rect);
        let scale_h = 14.0;
        let picture = Rect::from_min_max(rect.min + Vec2::new(0.0, scale_h), rect.max);
        // One point per row keeps the speed steady whatever the height.
        let shown = (picture.height() / ROWS as f32).min(1.0);
        let texture = self.texture.as_ref().expect("made above").id();
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, shown));
        painter.image(texture, picture, uv, Color32::WHITE);

        let x_of = |hz: f32| rect.left() + hz / MAX_HZ * rect.width();
        let small = FontId::monospace(10.0);
        for hz in (0..=MAX_HZ as u32).step_by(500) {
            let x = x_of(hz as f32);
            painter.line_segment([Pos2::new(x, rect.top() + 10.0), Pos2::new(x, picture.top())], Stroke::new(1.0_f32, Color32::GRAY));
            if hz > 0 && hz < MAX_HZ as u32 {
                painter.text(Pos2::new(x + 3.0, rect.top()), Align2::LEFT_TOP, hz, small.clone(), Color32::GRAY);
            }
        }
        for mark in &self.period_marks {
            let y = picture.top() + (self.row_count - mark) as f32 * picture.height() / (ROWS as f32 * shown);
            if y < picture.bottom() {
                painter.hline(rect.x_range(), y, Stroke::new(1.0_f32, Color32::from_white_alpha(90)));
            }
        }
        // Callsigns from the latest period, where there is room.
        let latest = self.lines.back().map_or(0, |l| l.start_ms);
        if now_ms().saturating_sub(latest) < 3 * u64::from(self.settings.mode.period_ms()) {
            let mut new: Vec<&Line> =
                self.lines.iter().rev().take_while(|l| l.start_ms == latest).filter(|l| !l.parsed.from.is_empty()).collect();
            new.sort_by_key(|l| (l.decode.freq_hz, !l.parsed.cq));
            let mut free = [f32::MIN; 2];
            for l in new {
                let x = x_of(l.decode.freq_hz as f32);
                let color = if is_to(&l.parsed, &self.settings.call) { RED } else if l.parsed.cq { GREEN } else { Color32::WHITE };
                let text = painter.layout_no_wrap(l.parsed.from.clone(), small.clone(), color);
                if x + text.size().x > rect.right() {
                    continue;
                }
                if let Some(lane) = free.iter().position(|f| *f < x) {
                    let at = Pos2::new(x, picture.bottom() - 13.0 * (lane + 1) as f32);
                    painter.rect_filled(Rect::from_min_size(at, text.size()), 0.0, Color32::from_black_alpha(150));
                    free[lane] = x + text.size().x + 4.0;
                    painter.galley(at, text, color);
                }
            }
        }
        // Receive marker, as wide as the signal.
        let tones = if self.settings.mode == Mode::Ft4 { 4.0 } else { 8.0 };
        let width = (tones * self.settings.mode.tone_spacing_hz()) as f32;
        let marker = Rect::from_x_y_ranges(x_of(self.rx_hz as f32)..=x_of(self.rx_hz as f32 + width), picture.top() - 4.0..=picture.top());
        painter.rect_filled(marker, 0.0, GREEN);
        painter.vline(x_of(self.rx_hz as f32), picture.y_range(), Stroke::new(1.0_f32, GREEN.gamma_multiply(0.6)));

        let hz_at = |p: Pos2| ((p.x - rect.left()) / rect.width() * MAX_HZ).max(0.0) as u32;
        if let Some(p) = response.interact_pointer_pos().filter(|_| response.clicked()) {
            self.set_rx(hz_at(p));
        }
        if let Some(p) = response.hover_pos() {
            response.on_hover_text_at_pointer(format!("{} Hz. Click to receive here.", hz_at(p)));
        }
    }

    fn band_activity(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("Band activity");
            ui.toggle_value(&mut self.filter.cq, "CQ");
            ui.toggle_value(&mut self.filter.pota, "POTA");
            ui.add(egui::TextEdit::singleline(&mut self.filter.text).hint_text("Filter: calls or words").desired_width(150.0));
            if (self.filter.cq || self.filter.pota || !self.filter.text.is_empty()) && ui.button("Show all").clicked() {
                self.filter = Filter::default();
            }
        });
        let my_call = &self.settings.call;
        let shown: Vec<usize> = (0..self.lines.len())
            .filter(|i| {
                let l = &self.lines[*i];
                self.filter.shows(&l.decode.message, &l.parsed, my_call)
            })
            .collect();
        if let Some(hz) = self.list(ui, "band", &shown) {
            self.set_rx(hz);
        }
    }

    fn my_activity(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("Calling me, and at");
            let mut hz = self.rx_hz;
            if ui.add(egui::DragValue::new(&mut hz).range(200..=MAX_HZ as u32).suffix(" Hz")).changed() {
                self.set_rx(hz);
            }
        });
        let shown: Vec<usize> = (0..self.lines.len())
            .filter(|i| {
                let l = &self.lines[*i];
                l.decode.freq_hz.abs_diff(self.rx_hz) <= 10 || is_to(&l.parsed, &self.settings.call)
            })
            .collect();
        if let Some(hz) = self.list(ui, "mine", &shown) {
            self.set_rx(hz);
        }
    }

    /// Show decodes, newest at the bottom. Returns the frequency of a clicked one.
    fn list(&self, ui: &mut egui::Ui, id: &str, shown: &[usize]) -> Option<u32> {
        let mut clicked = None;
        ui.label(RichText::new("UTC      dB   DT   Hz  Message").monospace().weak());
        let height = ui.text_style_height(&egui::TextStyle::Monospace);
        egui::ScrollArea::vertical().id_salt(id).auto_shrink(false).stick_to_bottom(true).show_rows(ui, height, shown.len(), |ui, range| {
            for i in range {
                let l = &self.lines[shown[i]];
                let d = &l.decode;
                let color = if is_to(&l.parsed, &self.settings.call) {
                    RED
                } else if l.parsed.cq {
                    GREEN
                } else {
                    Color32::from_gray(205)
                };
                let doubt = if d.low_confidence { " ?" } else { "" };
                let text = format!("{:06} {:>4} {:>4.1} {:>4}  {}{doubt}", d.utc, d.snr_db, d.dt_s, d.freq_hz, d.message);
                let label = egui::Label::new(RichText::new(text).monospace().color(color)).selectable(false).truncate().sense(Sense::click());
                let r = ui.add(label);
                // A line above the first message of each period.
                if i > 0 && self.lines[shown[i - 1]].start_ms != l.start_ms {
                    ui.painter().hline(ui.max_rect().x_range(), r.rect.top() - 1.0, Stroke::new(1.0_f32, Color32::from_gray(70)));
                }
                if r.on_hover_text(format!("{}. Click to receive at {} Hz.", l.band, d.freq_hz)).clicked() {
                    clicked = Some(d.freq_hz);
                }
            }
        });
        clicked
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let Some(mut s) = self.editing.take() else { return };
        let (mut open, mut done) = (true, false);
        egui::Window::new("Settings").open(&mut open).resizable(false).collapsible(false).show(ctx, |ui| {
            egui::Grid::new("settings").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label("Callsign");
                ui.text_edit_singleline(&mut s.call);
                ui.end_row();
                ui.label("Grid (4 or 6 characters)");
                ui.text_edit_singleline(&mut s.grid);
                ui.end_row();
                ui.label("Radio address");
                ui.add(egui::TextEdit::singleline(&mut s.radio_ip).hint_text("Blank to find it"));
                ui.end_row();
                ui.label("Antenna");
                ui.add(egui::TextEdit::singleline(&mut s.antenna).hint_text("Optional, for PSK Reporter"));
                ui.end_row();
            });
            ui.checkbox(&mut s.psk_reporter, "Report stations I hear to PSK Reporter");
            ui.label(RichText::new("This publishes your callsign, grid, antenna and the stations you hear on pskreporter.info.").weak());
            s.call = s.call.trim().to_uppercase();
            s.radio_ip = s.radio_ip.trim().to_string();
            s.grid = s.grid.trim().chars().enumerate().map(|(i, c)| if i < 4 { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() }).collect();
            let problem = if !s.call.is_empty() && !valid_call(&s.call) {
                Some("Check the callsign.")
            } else if !s.grid.is_empty() && !valid_grid(&s.grid) {
                Some("Check the grid. Example: FN42 or FN42ab.")
            } else if !s.radio_ip.is_empty() && s.radio_ip.parse::<std::net::IpAddr>().is_err() {
                Some("Check the radio address. Example: 192.168.1.50.")
            } else if s.psk_reporter && (s.call.is_empty() || s.grid.is_empty()) {
                Some("PSK Reporter needs your callsign and grid.")
            } else {
                None
            };
            if let Some(p) = problem {
                ui.colored_label(AMBER, p);
            }
            done = ui.add_enabled(problem.is_none(), egui::Button::new("Save")).clicked();
        });
        if done {
            // Keep what may have changed while the window was open.
            s.mode = self.settings.mode;
            s.flex_client_id = self.settings.flex_client_id.clone();
            s.waterfall_height = self.settings.waterfall_height;
            self.settings = s;
            self.save();
            self.configure();
        } else if open {
            self.editing = Some(s);
        }
    }

    fn take_screenshot(&mut self, ctx: &egui::Context) {
        let Some((seconds, file)) = &self.screenshot else { return };
        if self.opened.elapsed().as_secs_f32() < *seconds {
            return;
        }
        let picture = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| if let egui::Event::Screenshot { image, .. } = e { Some(image.clone()) } else { None })
        });
        let Some(p) = picture else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot);
            return;
        };
        let result = image::save_buffer(file, p.as_raw(), p.width() as u32, p.height() as u32, image::ExtendedColorType::Rgba8);
        if let Err(e) = result {
            eprintln!("could not save the picture: {e}");
        }
        self.screenshot = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.read_events();
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            // Always present, so the lists do not jump when a message appears.
            let (color, text) = self.warning().unwrap_or((Color32::GRAY, "Receive only".into()));
            ui.colored_label(color, text);
        });
        let waterfall = egui::TopBottomPanel::top("waterfall")
            .resizable(true)
            .default_height(self.settings.waterfall_height)
            .height_range(60.0..=(ctx.screen_rect().height() * 0.5).max(61.0))
            .frame(egui::Frame::none().inner_margin(egui::Margin { bottom: 4.0, ..Default::default() }))
            .show(ctx, |ui| self.waterfall(ui));
        self.settings.waterfall_height = waterfall.response.rect.height();
        egui::SidePanel::right("mine").default_width(ctx.screen_rect().width() * 0.45).width_range(260.0..=900.0).show(ctx, |ui| self.my_activity(ui));
        egui::CentralPanel::default().show(ctx, |ui| self.band_activity(ui));
        self.settings_window(ctx);
        self.take_screenshot(ctx);
        ctx.request_repaint_after(Duration::from_millis(200)); // keeps the clock moving
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.save();
        let _ = std::fs::remove_dir_all(receiver::work_folder());
    }
}

/// Waterfall color for a strength from 0 (noise) to 1 (strong).
fn heat(v: f32) -> Color32 {
    const STOPS: [[f32; 3]; 5] =
        [[0.0, 0.0, 25.0], [20.0, 40.0, 130.0], [30.0, 160.0, 190.0], [240.0, 220.0, 80.0], [255.0, 90.0, 60.0]];
    let v = v.clamp(0.0, 1.0) * (STOPS.len() - 1) as f32;
    let i = (v as usize).min(STOPS.len() - 2);
    let mix = |c: usize| (STOPS[i][c] + (STOPS[i + 1][c] - STOPS[i][c]) * (v - i as f32)) as u8;
    Color32::from_rgb(mix(0), mix(1), mix(2))
}
