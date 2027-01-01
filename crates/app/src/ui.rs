//! The main window.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, TextureOptions, Vec2};
use modem::{Decode, Mode};
use logging::{Database, Logbook, Qso, adif_file};
use qso::{Filter, Heard, MAX_SIGNALS, Parsed, Signal, Status, is_to, parse, describe_path};

use crate::bands::{BANDS, band_of, usual_freq};
use crate::receiver::{self, Background, Command, Controls, Event, now_ms};
use crate::save_dialog::SaveDialog;
use crate::settings::{self, RadioKind, Settings, valid_address, valid_call, valid_civ, valid_grid, valid_park, valid_port, valid_session};
use crate::spectrum::{BINS, MAX_HZ};

/// Waterfall rows kept: about 40 seconds.
const ROWS: usize = 240;
const MAX_LINES: usize = 3000;
const GREEN: Color32 = Color32::from_rgb(120, 220, 120);
const RED: Color32 = Color32::from_rgb(255, 110, 100);
const AMBER: Color32 = Color32::from_rgb(255, 190, 80);

struct Line {
    /// We sent this.
    mine: bool,
    start_ms: u64,
    band: &'static str,
    decode: Decode,
    parsed: Parsed,
    /// Cleared from the list on the right.
    cleared: bool,
    /// The same for the list of band activity.
    band_cleared: bool,
}

/// What was clicked in a list.
enum Click {
    Listen(u32),
    /// Work the station that sent the message with this position in `lines`.
    Work(usize),
}

/// How things stand with the radio.
enum Connection {
    Off,
    /// Trying, and why the last try failed.
    Trying(Option<String>),
    On(String),
}

impl Connection {
    fn is_on(&self) -> bool {
        matches!(self, Connection::On(_))
    }
}

pub struct App {
    /// None only while closing.
    background: Option<Background>,
    log_file: PathBuf,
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
    tx_hz: u32,
    /// Call CQ in the first (even) periods.
    cq_first: bool,
    qso: Status,
    sending: Vec<Signal>,
    power: Option<u32>,
    watts: f32,
    swr: f32,
    /// The contacts of the last 8 hours, oldest first.
    log: Vec<Qso>,
    dial_hz: u64,
    /// What to tell the operator if the radio is in the wrong mode.
    wrong_mode: Option<String>,
    link: Connection,
    notice: Option<(String, Instant)>,
    /// The fault that switched transmitting off, until it is used again.
    fault: Option<String>,
    /// Typical time offset in the last full period.
    time_offset: Option<f32>,
    /// Asking where to save the contacts of this POTA session.
    export: Option<(i64, SaveDialog)>,
    screenshot: Option<(f32, PathBuf)>,
    opened: Instant,
}

impl App {
    pub fn new(cc: &eframe::CreationContext, screenshot: Option<(f32, PathBuf)>) -> App {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let settings = Settings::load();
        let log_file = settings::folder().unwrap_or_default().join("log.adi");
        let controls = Controls { settings: settings.clone(), rx_hz: 1500, tx_hz: 1500 };
        let background = receiver::start(cc.egui_ctx.clone(), controls, log_file.clone(), None);
        let app = App {
            background: Some(background),
            log_file,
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
            tx_hz: 1500,
            cq_first: true,
            qso: Status::default(),
            sending: Vec::new(),
            power: None,
            watts: 0.0,
            swr: 1.0,
            log: Vec::new(),
            dial_hz: 0,
            wrong_mode: None,
            link: Connection::Off,
            notice: None,
            fault: None,
            time_offset: None,
            export: None,
            screenshot,
            opened: Instant::now(),
        };
        app.configure();
        if app.screenshot.is_some() {
            app.send(Command::Connect);
        }
        app
    }

    fn send(&self, c: Command) {
        if let Some(b) = &self.background {
            b.send(c);
        }
    }

    fn configure(&self) {
        self.send(Command::Configure(Controls { settings: self.settings.clone(), rx_hz: self.rx_hz, tx_hz: self.tx_hz }));
    }

    fn set_rx(&mut self, hz: u32) {
        self.rx_hz = hz.clamp(200, MAX_HZ as u32);
        self.configure();
    }

    fn set_tx(&mut self, hz: u32) {
        // A transmission in progress keeps its frequency.
        self.tx_hz = hz.clamp(200, MAX_HZ as u32 - 200);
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
        // Every period gets its line, also while transmitting pauses the picture.
        let period = now_ms() / u64::from(self.settings.mode.period_ms());
        if period != self.last_period {
            self.last_period = period;
            if self.period_marks.front() != Some(&self.row_count) {
                self.period_marks.push_front(self.row_count);
                self.period_marks.truncate(20);
            }
        }
        let events: Vec<Event> = self.background.iter().flat_map(|b| b.events.try_iter()).collect();
        for event in events {
            match event {
                Event::Connecting => self.link = Connection::Trying(None),
                Event::Connected { radio } => self.link = Connection::On(radio),
                Event::Lost { why } => {
                    self.link = Connection::Trying(Some(why));
                    self.power = None;
                }
                Event::Disconnected => {
                    self.link = Connection::Off;
                    self.power = None;
                    (self.dial_hz, self.wrong_mode) = (0, None);
                    self.time_offset = None;
                }
                Event::Qso(status) => {
                    if status.enabled {
                        self.fault = None;
                    }
                    self.qso = status;
                }
                Event::TransmitOff(why) => {
                    let s = now_ms() / 1000;
                    self.fault = Some(format!("Transmitting stopped at {:02}:{:02} UTC: {why}", s / 3600 % 24, s / 60 % 60));
                }
                Event::Sending(signals) => {
                    (self.watts, self.swr) = (0.0, 1.0);
                    for signal in &signals {
                        let period = u64::from(self.settings.mode.period_ms());
                        let start_ms = now_ms() / period * period;
                        let s = start_ms / 1000 % 86_400;
                        let decode = Decode {
                            utc: (s / 3600 * 10_000 + s / 60 % 60 * 100 + s % 60) as u32,
                            snr_db: 0,
                            dt_s: 0.0,
                            freq_hz: signal.freq_hz,
                            message: signal.text.clone(),
                            low_confidence: false,
                            ap: None,
                        };
                        let band = band_of(self.dial_hz).unwrap_or("");
                        self.lines.push_back(Line { mine: true, start_ms, band, decode, parsed: Parsed::default(), cleared: false, band_cleared: false });
                    }
                    self.sending = signals;
                }
                Event::Power(p) => self.power = Some(p),
                Event::Meters { watts, swr } => (self.watts, self.swr) = (watts, swr),
                Event::Log(list) => self.log = list,
                Event::Logged(q) => {
                    let to = &self.settings.log_address;
                    let sent = if to.is_empty() { "not sent to a logging program".into() } else { format!("sent to {to}") };
                    self.notify(format!("Logged {}, {sent}", q.call));
                }
                Event::Dial { hz, radio_mode, needs } => {
                    self.dial_hz = hz;
                    self.wrong_mode = needs.map(|m| format!("The radio is in {radio_mode}. Choose a band to switch it to {m}."));
                }
                Event::Row(row) => {
                    self.row_count += 1;
                    self.rows.push_front(row);
                    self.rows.truncate(ROWS);
                    self.rows_changed = true;
                }
                Event::Decodes { start_ms, dial_hz, mode, last_pass, list } => {
                    let band = band_of(dial_hz).unwrap_or("");
                    for decode in list {
                        let parsed = parse(&decode.message);
                        self.lines.push_back(Line { mine: false, start_ms, band, decode, parsed, cleared: false, band_cleared: false });
                    }
                    while self.lines.len() > MAX_LINES {
                        self.lines.pop_front();
                    }
                    if last_pass && mode == self.settings.mode {
                        let mut dt: Vec<f32> =
                            self.lines.iter().rev().take(300).filter(|l| l.start_ms == start_ms && !l.mine).map(|l| l.decode.dt_s).collect();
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
            ui.add_enabled_ui(self.link.is_on(), |ui| {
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
                self.send(Command::Tune(hz));
            }
            ui.separator();
            let now = now_ms();
            let s = now / 1000 % 86_400;
            ui.label(RichText::new(format!("{:02}:{:02}:{:02} UTC", s / 3600, s / 60 % 60, s % 60)).monospace().size(16.0));
            let period = u64::from(self.settings.mode.period_ms());
            let into = (now % period) as f32;
            ui.add(egui::ProgressBar::new(into / period as f32).desired_width(110.0).text(format!("{:.0} s", (into / 1000.0).floor())));
            let even = (now / period).is_multiple_of(2);
            ui.label(RichText::new(if even { "Even" } else { "Odd " }).monospace().size(16.0)).on_hover_text("The current period. Call CQ uses the even or the odd ones, as chosen below.");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let export = ui.add_enabled(self.export.is_none(), egui::Button::new("Export POTA"));
                if export.on_hover_text("Save the contacts of the POTA session in Settings as an ADIF file, to upload to POTA").clicked() {
                    self.ask_export();
                }
                if ui.button("Settings").clicked() && self.editing.is_none() {
                    self.editing = Some(self.settings.clone());
                }
            });
        });
    }

    /// The radio, and the most useful message. Always present, so the lists do
    /// not jump when a message appears.
    fn connection_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let off = matches!(self.link, Connection::Off);
            let (text, tip, command) = if off {
                ("Connect", "Connect to the radio chosen in Settings", Command::Connect)
            } else {
                ("Disconnect", "Stop transmitting and leave the radio", Command::Disconnect)
            };
            let text = RichText::new(text).strong();
            let button = if off { egui::Button::new(text).fill(Color32::from_rgb(0, 92, 128)) } else { egui::Button::new(text) };
            if ui.add(button).on_hover_text(tip).clicked() {
                self.send(command);
            }
            match &self.link {
                Connection::On(radio) => ui.colored_label(GREEN, radio),
                Connection::Trying(_) => ui.colored_label(AMBER, format!("{}, connecting", self.settings.radio.name())),
                Connection::Off => ui.weak(format!("{}, not connected", self.settings.radio.name())),
            };
            ui.separator();
            let (color, text) = self.warning().unwrap_or((Color32::GRAY, "Receiving".into()));
            ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
        });
    }

    fn pota_contacts(&self, session: i64) -> io::Result<Vec<(Qso, String)>> {
        let (database, _) = Database::open(&self.log_file.with_extension("sqlite"), &Logbook::new(self.log_file.clone()))?;
        database.pota_session(session)
    }

    /// Ask where to save the contacts of the POTA session in Settings.
    fn ask_export(&mut self) {
        let Some(session) = self.settings.session() else {
            return self.notify("Enter the POTA session ID in Settings first".into());
        };
        let contacts = match self.pota_contacts(session) {
            Ok(c) => c,
            Err(e) => return self.notify(format!("Cannot read the log database: {e}")),
        };
        let Some((first, _)) = contacts.first() else {
            return self.notify(format!("No contacts are logged with POTA session ID {session}"));
        };
        let name = format!("{}{}-{}.adi", first.my_call, first.my_park, first.start.date()).replace('/', "-");
        let title = format!("Export {} of POTA session {session}", count(contacts.len()));
        match SaveDialog::open(&title, &name, "adi") {
            Ok(dialog) => self.export = Some((session, dialog)),
            Err(e) => self.notify(format!("Cannot export: {e}")),
        }
    }

    /// Write the file once the operator has chosen where.
    fn finish_export(&mut self) {
        let Some((session, file)) = self.export.as_ref().and_then(|(s, d)| Some((*s, d.answer()?))) else { return };
        self.export = None;
        let Some(file) = file else { return }; // cancelled
        // Read again, for contacts made while the dialog was open.
        let result = self.pota_contacts(session).and_then(|contacts| {
            export(&contacts, &file, &self.log_file)?;
            Ok(contacts.len())
        });
        self.notify(match result {
            Ok(n) => format!("Exported {} of POTA session {session} to {}", count(n), file.display()),
            Err(e) => format!("NOT exported: {e}"),
        });
    }

    /// The most useful message right now, if any.
    fn warning(&self) -> Option<(Color32, String)> {
        if let Connection::Trying(why) = &self.link {
            return Some(match why {
                Some(why) => (RED, format!("Not receiving: {why}. Trying again.")),
                None => (AMBER, "Connecting to the radio".into()),
            });
        }
        if let Some((text, _)) = self.notice.as_ref().filter(|n| n.1.elapsed() < Duration::from_secs(15)) {
            return Some((AMBER, text.clone()));
        }
        if !self.link.is_on() {
            return Some((AMBER, "Press Connect, or choose the radio in Settings first.".into()));
        }
        if let Some(fault) = &self.fault {
            return Some((RED, format!("{fault}. Press Resume or Call CQ to go on.")));
        }
        if let Some(text) = &self.wrong_mode {
            return Some((AMBER, text.clone()));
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
        let latest = self.lines.iter().rev().find(|l| !l.mine).map_or(0, |l| l.start_ms);
        if now_ms().saturating_sub(latest) < 3 * u64::from(self.settings.mode.period_ms()) {
            let mut new: Vec<&Line> =
                self.lines.iter().rev().take(300).filter(|l| l.start_ms == latest && !l.parsed.from.is_empty()).collect();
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
        // Markers as wide as a signal: receive below the scale, transmit above it.
        let tones = if self.settings.mode == Mode::Ft4 { 4.0 } else { 8.0 };
        let width = (tones * self.settings.mode.tone_spacing_hz()) as f32;
        let marker = Rect::from_x_y_ranges(x_of(self.rx_hz as f32)..=x_of(self.rx_hz as f32 + width), picture.top() - 4.0..=picture.top());
        painter.rect_filled(marker, 0.0, GREEN);
        painter.vline(x_of(self.rx_hz as f32), picture.y_range(), Stroke::new(1.0_f32, GREEN.gamma_multiply(0.6)));
        let tx = self.tx_hz as f32;
        painter.rect_filled(Rect::from_x_y_ranges(x_of(tx)..=x_of(tx + width), rect.top()..=rect.top() + 4.0), 0.0, RED);
        painter.vline(x_of(tx), picture.y_range(), Stroke::new(1.0_f32, RED.gamma_multiply(0.6)));

        for c in &self.qso.contacts {
            let x = x_of(c.tx_hz as f32)..=x_of(c.tx_hz as f32 + width);
            painter.rect_filled(Rect::from_x_y_ranges(x, rect.top()..=rect.top() + 4.0), 0.0, AMBER);
            painter.vline(x_of(c.tx_hz as f32), picture.y_range(), Stroke::new(1.0_f32, AMBER.gamma_multiply(0.6)));
        }

        let hz_at = |p: Pos2| ((p.x - rect.left()) / rect.width() * MAX_HZ).max(0.0) as u32;
        if let Some(p) = response.interact_pointer_pos().filter(|_| response.clicked()) {
            self.set_rx(hz_at(p));
        }
        if let Some(p) = response.interact_pointer_pos().filter(|_| response.secondary_clicked()) {
            self.set_tx(hz_at(p));
        }
        if let Some(p) = response.hover_pos() {
            response.on_hover_text_at_pointer(format!("{} Hz. Click to receive here, right-click to transmit here.", hz_at(p)));
        }
    }

    fn band_activity(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.strong("Band activity");
            ui.toggle_value(&mut self.filter.cq, "CQ");
            ui.toggle_value(&mut self.filter.pota, "POTA");
            // As wide as leaves room for the buttons after it.
            let width = (ui.available_size_before_wrap().x - 140.0).clamp(150.0, 320.0);
            ui.add(egui::TextEdit::singleline(&mut self.filter.text).hint_text("Calls or text, with commas").desired_width(width));
            self.filter.text.make_ascii_uppercase();
            if ui.button("Clear").on_hover_text("Empty this list. What is typed here, and the other lists, stay.").clicked() {
                self.lines.iter_mut().for_each(|l| l.band_cleared = true);
            }
            if (self.filter.cq || self.filter.pota || !self.filter.text.is_empty()) && ui.button("Show all").clicked() {
                self.filter = Filter::default();
            }
        });
        let shown: Vec<usize> = (0..self.lines.len())
            .filter(|i| {
                let l = &self.lines[*i];
                !l.mine && !l.band_cleared && self.filter.shows(&l.decode.message, &l.parsed)
            })
            .collect();
        let click = self.list(ui, "band", &shown);
        self.clicked(click);
    }

    /// The stations being worked, each with its next message, and those waiting.
    fn contacts(&self, ui: &mut egui::Ui) {
        if self.qso.contacts.is_empty() && self.qso.waiting.is_empty() {
            return;
        }
        ui.strong(if self.qso.enabled { "Working now" } else { "Paused" });
        for c in &self.qso.contacts {
            ui.horizontal(|ui| {
                if ui.small_button("Drop").on_hover_text("Stop working this station").clicked() {
                    self.send(Command::Drop(c.call.clone()));
                }
                if ui.add_enabled(!c.logged, egui::Button::new(if c.logged { "Logged" } else { "Log" }).small()).clicked() {
                    self.send(Command::LogNow(c.call.clone()));
                }
                let again = if c.tries > 0 { format!("  (sent {}x)", c.tries) } else { String::new() };
                let text = format!("{:>4} Hz  {}{again}", c.tx_hz, c.next);
                ui.add(egui::Label::new(RichText::new(text).monospace().color(AMBER)).truncate());
            });
        }
        if !self.qso.waiting.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label("Waiting:");
                for call in &self.qso.waiting {
                    if ui.small_button(call).on_hover_text("Click to drop this station").clicked() {
                        self.send(Command::Drop(call.clone()));
                    }
                }
            });
        }
        ui.separator();
    }

    fn my_activity(&mut self, ui: &mut egui::Ui) {
        self.contacts(ui);
        ui.horizontal(|ui| {
            ui.strong("Calling me, and at");
            let mut hz = self.rx_hz;
            if ui.add(egui::DragValue::new(&mut hz).range(200..=MAX_HZ as u32).suffix(" Hz")).changed() {
                self.set_rx(hz);
            }
            if ui.button("Clear").on_hover_text("Empty this list. Contacts in progress and the other lists stay.").clicked() {
                self.lines.iter_mut().for_each(|l| l.cleared = true);
            }
        });
        let shown: Vec<usize> = (0..self.lines.len())
            .filter(|i| {
                let l = &self.lines[*i];
                !l.cleared && (l.mine || l.decode.freq_hz.abs_diff(self.rx_hz) <= 10 || is_to(&l.parsed, &self.settings.call))
            })
            .collect();
        let click = self.list(ui, "mine", &shown);
        self.clicked(click);
    }

    fn clicked(&mut self, click: Option<Click>) {
        match click {
            None => {}
            Some(Click::Listen(hz)) => self.set_rx(hz),
            Some(Click::Work(i)) => {
                let l = &self.lines[i];
                let call = l.parsed.from.clone();
                if call.is_empty() {
                    return self.notify("That message does not show who sent it".into());
                }
                if l.band != band_of(self.dial_hz).unwrap_or("") {
                    return self.notify("That was heard on another band".into());
                }
                if self.qso.waiting.contains(&call) {
                    return self.notify(format!("{call} is already waiting to be worked"));
                }
                // The latest thing they sent, which may not be this line.
                let last = self.lines.iter().rev().find(|l| !l.mine && l.parsed.from == call).unwrap_or(l);
                let (start_ms, heard) = (last.start_ms, heard(&last.decode));
                let known = self.qso.contacts.iter().any(|c| c.call == call);
                self.send(if known { Command::Answer { start_ms, heard } } else { Command::Work(vec![(start_ms, heard)]) });
            }
        }
    }

    /// Everything about transmitting, always in the same place.
    fn transmit_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let stop = egui::Button::new(RichText::new("STOP TX").strong().color(Color32::WHITE)).fill(Color32::from_rgb(170, 30, 30));
            if ui.add_sized([90.0, 28.0], stop).on_hover_text("Stop at once. Esc does the same.").clicked() {
                self.send(Command::Stop);
            }
            let ready = self.link.is_on() && valid_call(&self.settings.call) && valid_grid(&self.settings.grid);
            ui.add_enabled_ui(ready, |ui| {
                if ui.button("Call CQ").on_hover_text("Call CQ and work everyone who answers, until you press STOP TX.").clicked() {
                    self.send(Command::CallCq { first: self.cq_first, tag: "" });
                }
                if ui.button("Call CQ POTA").on_hover_text("The same, calling CQ POTA").clicked() {
                    self.send(Command::CallCq { first: self.cq_first, tag: "POTA" });
                }
                let left = !self.qso.contacts.is_empty() || !self.qso.waiting.is_empty() || self.qso.cq_mode;
                let can_resume = !self.qso.enabled && left;
                if ui.add_enabled(can_resume, egui::Button::new("Resume")).on_hover_text("Go on with these contacts").clicked() {
                    self.send(Command::Resume);
                }
                let mut auto = self.qso.auto;
                let tip = "Work everyone who calls me, and every station calling CQ that was not worked on this band in the last 8 hours, strongest first. Skips directed calls such as CQ DX, and CQ POTA unless Auto work POTA is on. STOP TX switches it off.";
                if ui.checkbox(&mut auto, "Auto answer").on_hover_text(tip).changed() {
                    self.send(Command::AutoAnswer(auto));
                }
                let mut pota = self.qso.pota;
                let tip = "Listen for stations calling CQ POTA and work those not worked on this band in the last 8 hours, strongest first. Also works everyone who calls me. Works alone, with Auto answer, or while calling CQ. STOP TX switches it off.";
                if ui.checkbox(&mut pota, "Auto work POTA").on_hover_text(tip).changed() {
                    self.send(Command::AutoPota(pota));
                }
            });
            ui.separator();
            let join = |list: Vec<&str>| list.join("  |  ");
            let mut next = join(self.qso.contacts.iter().map(|c| c.next.as_str()).collect());
            if next.is_empty() {
                next = self.qso.cq.clone();
            }
            let (color, text) = if !self.sending.is_empty() {
                (RED, format!("SENDING  {}", join(self.sending.iter().map(|s| s.text.as_str()).collect())))
            } else if self.qso.enabled && next.is_empty() && self.qso.auto {
                (AMBER, "Listening for stations to answer".into())
            } else if self.qso.enabled && next.is_empty() && self.qso.pota {
                (AMBER, "Listening for stations calling CQ POTA".into())
            } else if self.qso.enabled && next.is_empty() {
                (AMBER, "Listening until the waiting stations are free".into())
            } else if self.qso.enabled {
                (AMBER, format!("Next ({}): {next}", if self.qso.first { "even" } else { "odd" }))
            } else if !self.link.is_on() {
                (Color32::GRAY, "Transmit off. Not connected".into())
            } else if !ready {
                (Color32::GRAY, "To transmit, enter your callsign and grid in Settings".into())
            } else if !next.is_empty() {
                (Color32::GRAY, format!("Transmit off. Paused at: {next}"))
            } else {
                (Color32::GRAY, "Transmit off. Double-click stations to work them".into())
            };
            ui.add(egui::Label::new(RichText::new(text).monospace().size(15.0).color(color)).truncate());
        });
        ui.horizontal(|ui| {
            ui.label("Transmit at");
            let mut hz = self.tx_hz;
            if ui.add(egui::DragValue::new(&mut hz).range(200..=MAX_HZ as u32 - 200).suffix(" Hz")).changed() {
                self.set_tx(hz);
            }
            if ui.button("Same as receive").clicked() {
                self.set_tx(self.rx_hz);
            }
            ui.separator();
            ui.label("CQ in");
            ui.selectable_value(&mut self.cq_first, true, "even");
            ui.selectable_value(&mut self.cq_first, false, "odd");
            ui.label("periods");
            ui.separator();
            ui.label("Stations at once");
            let mut n = self.settings.signals;
            let help = "They share the power. Compared with one signal, each of two gets a quarter, and each of three a ninth.";
            if ui.add(egui::DragValue::new(&mut n).range(1..=MAX_SIGNALS).speed(0.03)).on_hover_text(help).changed() {
                self.settings.signals = n;
                self.configure();
            }
            ui.separator();
            ui.label("Power");
            if let Some(mut p) = self.power {
                let r = ui.add(egui::Slider::new(&mut p, 0..=100));
                self.power = Some(p);
                // Set it once the choice is made, not all along the way.
                if r.drag_stopped() || (r.changed() && !r.dragged()) {
                    self.settings.power = p;
                    self.send(Command::Power(p));
                }
            } else {
                ui.weak("unknown");
            }
            ui.separator();
            if !self.sending.is_empty() && self.settings.radio == RadioKind::Icom {
                // SDR-Control does not pass on its meters.
                ui.colored_label(RED, "Transmitting");
            } else if !self.sending.is_empty() {
                ui.label(RichText::new(format!("{:5.1} W", self.watts)).monospace());
                let color = if self.swr > 2.0 { RED } else { GREEN };
                ui.label(RichText::new(format!("SWR {:.1}", self.swr)).monospace().color(color));
            } else {
                ui.weak("Not transmitting");
            }
        });
    }

    fn log_list(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("Log");
            ui.weak(format!("{} in 8 hours.", self.log.len()));
            if self.settings.log_address.is_empty() {
                ui.colored_label(RED, "Contacts are NOT sent to a logging program");
                if ui.small_button("Set its address").clicked() {
                    self.editing = Some(self.settings.clone());
                }
            } else {
                ui.weak(format!("Sending to {}", self.settings.log_address));
            }
            if !self.settings.park.is_empty() {
                let session = self.settings.session().map_or("no session ID".into(), |s| format!("session {s}"));
                ui.colored_label(AMBER, format!("POTA {}, {session}", self.settings.park)).on_hover_text("Contacts are logged from this park. Clear it in Settings when you leave.");
            }
        });
        let mut resend = None;
        let height = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical().id_salt("log").auto_shrink(false).show_rows(ui, height, self.log.len(), |ui, range| {
            // Newest at the top.
            for q in self.log.iter().rev().skip(range.start).take(range.len()) {
                ui.horizontal(|ui| {
                    let (date, time) = (q.start.date(), q.start.time());
                    let text = format!(
                        "{}-{} {}:{} {:<10} {:<4} {:<4} {:<4} {:>3} {:>3}",
                        &date[4..6], &date[6..], &time[..2], &time[2..4], q.call, q.grid, q.band, q.mode, q.report_sent, q.report_received
                    );
                    ui.label(RichText::new(text).monospace());
                    if ui.small_button("Resend").on_hover_text("Send this contact to the logging program again").clicked() {
                        resend = Some(q.clone());
                    }
                });
            }
        });
        if let Some(q) = resend {
            if self.settings.log_address.is_empty() {
                self.notify("Enter the logging program's address in Settings first".into());
            } else {
                self.send(Command::Resend(Box::new(q)));
            }
        }
    }

    /// Show decodes, newest at the bottom.
    fn list(&self, ui: &mut egui::Ui, id: &str, shown: &[usize]) -> Option<Click> {
        let mut clicked = None;
        // Stations being worked, or waiting, stand out.
        let working: Vec<&str> =
            self.qso.contacts.iter().map(|c| c.call.as_str()).chain(self.qso.waiting.iter().map(String::as_str)).collect();
        let worked: HashSet<(&str, &str)> = self.log.iter().map(|q| (q.call.as_str(), q.band.as_str())).collect();
        ui.label(RichText::new("UTC      dB   DT   Hz  Message").monospace().weak());
        let height = ui.text_style_height(&egui::TextStyle::Monospace);
        egui::ScrollArea::vertical().id_salt(id).auto_shrink(false).stick_to_bottom(true).show_rows(ui, height, shown.len(), |ui, range| {
            for i in range {
                let l = &self.lines[shown[i]];
                let d = &l.decode;
                let color = if l.mine {
                    AMBER
                } else if is_to(&l.parsed, &self.settings.call) {
                    RED
                } else if l.parsed.cq && !worked.contains(&(l.parsed.from.as_str(), l.band)) {
                    GREEN
                } else {
                    Color32::from_gray(205)
                };
                let doubt = if d.low_confidence { " ?" } else { "" };
                // How far away a station calling CQ is, and in which direction.
                let path = if l.parsed.cq { describe_path(&self.settings.grid, &l.parsed.grid) } else { None };
                // In a column: "CQ POTA KP4ABC/P FN42 ?" is the longest with a grid.
                let message = match path {
                    Some(p) => format!("{:<23} {p}", format!("{}{doubt}", d.message)),
                    None => format!("{}{doubt}", d.message),
                };
                let text = if l.mine {
                    format!("{:06}   Tx      {:>4}  {}", d.utc, d.freq_hz, d.message)
                } else {
                    format!("{:06} {:>4} {:>4.1} {:>4}  {message}", d.utc, d.snr_db, d.dt_s, d.freq_hz)
                };
                let mut text = RichText::new(text).monospace().color(color);
                if !l.mine && working.contains(&l.parsed.from.as_str()) {
                    text = text.background_color(Color32::from_rgb(0, 70, 110));
                }
                let label = egui::Label::new(text).selectable(false).truncate().sense(Sense::click());
                let r = ui.add(label);
                // A line above the first message of each period.
                if i > 0 && self.lines[shown[i - 1]].start_ms != l.start_ms {
                    ui.painter().hline(ui.max_rect().x_range(), r.rect.top() - 1.0, Stroke::new(1.0_f32, Color32::from_gray(70)));
                }
                if l.mine {
                    continue;
                }
                let r = r.on_hover_text(format!("{}. Click to receive at {} Hz. Double-click to WORK this station, along with any others.", l.band, d.freq_hz));
                if r.double_clicked() {
                    clicked = Some(Click::Work(shown[i]));
                } else if r.clicked() {
                    clicked = Some(Click::Listen(d.freq_hz));
                }
            }
        });
        clicked
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let Some(mut s) = self.editing.take() else { return };
        let (mut open, mut done) = (true, false);
        egui::Window::new("Settings").open(&mut open).resizable(false).collapsible(false).vscroll(true).show(ctx, |ui| {
            egui::Grid::new("settings").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label("Callsign");
                ui.text_edit_singleline(&mut s.call);
                ui.end_row();
                ui.label("Grid (4 or 6 characters)");
                ui.text_edit_singleline(&mut s.grid);
                ui.end_row();
                ui.label("Radio to connect to");
                ui.horizontal(|ui| {
                    for kind in RadioKind::ALL {
                        ui.radio_value(&mut s.radio, kind, kind.name());
                    }
                });
                ui.end_row();
                ui.strong("FlexRadio");
                ui.end_row();
                ui.label("IP address");
                ui.add(egui::TextEdit::singleline(&mut s.flex_ip).hint_text("Blank to find it"));
                ui.end_row();
                ui.strong("Icom");
                ui.label(RichText::new("Through SDR-Control.").weak());
                ui.end_row();
                ui.label("IP address");
                ui.add(egui::TextEdit::singleline(&mut s.icom_ip).hint_text("Where SDR-Control runs. 127.0.0.1 is here"));
                ui.end_row();
                ui.label("Control port");
                ui.add(egui::TextEdit::singleline(&mut s.icom_port).hint_text("The port of SDR-Control's CAT server"));
                ui.end_row();
                ui.label("CI-V address (hex)");
                ui.add(egui::TextEdit::singleline(&mut s.icom_civ).hint_text("Like 94, usual for an IC-7300"));
                ui.end_row();
                ui.label("Receive audio device");
                device(ui, &mut s.icom_audio_in, sound::Direction::In, "Like CommonRadioAudio Out 1");
                ui.end_row();
                ui.label("Transmit audio device");
                device(ui, &mut s.icom_audio_out, sound::Direction::Out, "Like CommonRadioAudio In 1");
                ui.end_row();
                ui.strong("Station");
                ui.end_row();
                ui.label("Antenna");
                ui.add(egui::TextEdit::singleline(&mut s.antenna).hint_text("Optional, for PSK Reporter"));
                ui.end_row();
                ui.label("POTA park");
                ui.add(egui::TextEdit::singleline(&mut s.park).hint_text("Like US-1234. Blank if not in a park"));
                ui.end_row();
                ui.label("POTA session ID");
                ui.add(egui::TextEdit::singleline(&mut s.pota_session).hint_text("A new number for each activation"));
                ui.end_row();
            });
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Send contacts to a logging program at");
                ui.add(egui::TextEdit::singleline(&mut s.log_address).hint_text("Blank for none").desired_width(130.0));
            });
            ui.label(RichText::new("The other computer's address, or your network's broadcast address, such as 192.168.1.255.").weak());
            ui.label(RichText::new(format!("Every contact is also saved in {}, and in log.sqlite beside it", self.log_file.display())).weak());
            ui.separator();
            s.log_address = s.log_address.trim().to_string();
            ui.checkbox(&mut s.psk_reporter, "Report stations I hear to PSK Reporter");
            ui.label(RichText::new("This publishes your callsign, grid, antenna and the stations you hear on pskreporter.info.").weak());
            s.call = s.call.trim().to_uppercase();
            s.park = s.park.trim().to_uppercase();
            s.pota_session = s.pota_session.trim().to_string();
            for text in [&mut s.flex_ip, &mut s.icom_ip, &mut s.icom_port] {
                *text = text.trim().to_string();
            }
            s.icom_civ = s.icom_civ.trim().to_uppercase();
            s.grid = s.grid.trim().chars().enumerate().map(|(i, c)| if i < 4 { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() }).collect();
            let problem = if !s.call.is_empty() && !valid_call(&s.call) {
                Some("Check the callsign.")
            } else if !s.grid.is_empty() && !valid_grid(&s.grid) {
                Some("Check the grid. Example: FN42 or FN42ab.")
            } else if !s.park.is_empty() && !valid_park(&s.park) {
                Some("Check the POTA park. Example: US-1234.")
            } else if !s.pota_session.is_empty() && !valid_session(&s.pota_session) {
                Some("Check the POTA session ID. It is a whole number, such as 48213.")
            } else if !s.flex_ip.is_empty() && s.flex_ip.parse::<std::net::IpAddr>().is_err() {
                Some("Check the FlexRadio IP address. Example: 192.168.1.50.")
            } else if !s.icom_ip.is_empty() && s.icom_ip.parse::<std::net::IpAddr>().is_err() {
                Some("Check the Icom IP address. Example: 127.0.0.1.")
            } else if !s.icom_port.is_empty() && !valid_port(&s.icom_port) {
                Some("Check the Icom control port. It is a whole number from 1 to 65535.")
            } else if !s.icom_civ.is_empty() && !valid_civ(&s.icom_civ) {
                Some("Check the Icom CI-V address. It is two hex digits from 01 to DF, such as 94.")
            } else if !s.log_address.is_empty() && !valid_address(&s.log_address) {
                Some("Check the logging program's address. Example: 192.168.1.255.")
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
            s.power = self.settings.power;
            s.signals = self.settings.signals;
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
        self.finish_export();
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.send(Command::Stop);
        }
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            self.connection_bar(ui);
            ui.add_space(2.0);
        });
        let waterfall = egui::TopBottomPanel::top("waterfall")
            .resizable(true)
            .default_height(self.settings.waterfall_height)
            .height_range(60.0..=(ctx.screen_rect().height() * 0.5).max(61.0))
            .frame(egui::Frame::none().fill(ctx.style().visuals.panel_fill).inner_margin(egui::Margin { bottom: 4.0, ..Default::default() }))
            .show(ctx, |ui| self.waterfall(ui));
        self.settings.waterfall_height = waterfall.response.rect.height();
        egui::TopBottomPanel::bottom("transmit").show(ctx, |ui| {
            ui.add_space(4.0);
            self.transmit_bar(ui);
            ui.add_space(4.0);
        });
        egui::SidePanel::right("mine").default_width(ctx.screen_rect().width() * 0.48).width_range(260.0..=900.0).show(ctx, |ui| {
            egui::TopBottomPanel::bottom("log").resizable(true).default_height(150.0).show_inside(ui, |ui| self.log_list(ui));
            egui::CentralPanel::default().frame(egui::Frame::none()).show_inside(ui, |ui| self.my_activity(ui));
        });
        egui::CentralPanel::default().show(ctx, |ui| self.band_activity(ui));
        self.settings_window(ctx);
        self.take_screenshot(ctx);
        ctx.request_repaint_after(Duration::from_millis(200)); // keeps the clock moving
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.save();
        self.background = None; // waits until the radio is no longer transmitting
        let _ = std::fs::remove_dir_all(receiver::work_folder(&self.log_file));
    }
}

fn count(contacts: usize) -> String {
    format!("{contacts} contact{}", if contacts == 1 { "" } else { "s" })
}

/// Write these contacts as an ADIF file, but never over our own log.
fn export(contacts: &[(Qso, String)], file: &Path, log_file: &Path) -> io::Result<()> {
    let real = |p: &Path| p.canonicalize().ok();
    if [log_file.to_path_buf(), log_file.with_extension("sqlite")].iter().any(|ours| real(ours).is_some_and(|p| Some(p) == real(file))) {
        return Err(io::Error::other("that is the program's own log. Choose another name"));
    }
    std::fs::write(file, adif_file(contacts.iter().map(|c| c.1.as_str())))
}

fn heard(d: &Decode) -> Heard {
    Heard { message: d.message.clone(), snr_db: d.snr_db, freq_hz: d.freq_hz, doubtful: d.low_confidence }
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

/// The name of a sound device, typed or chosen from a menu.
fn device(ui: &mut egui::Ui, name: &mut String, direction: sound::Direction, hint: &str) {
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(name).hint_text(hint).desired_width(200.0));
        ui.menu_button("Choose", |ui| {
            for d in sound::devices(direction) {
                if ui.button(&d).clicked() {
                    *name = d;
                    ui.close_menu();
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use logging::Utc;

    #[test]
    fn exports_but_never_over_the_log() {
        let folder = std::env::temp_dir().join(format!("export-test-{}", std::process::id()));
        let (log, file) = (folder.join("log.adi"), folder.join("K1ABCUS-1234.adi"));
        let q = Qso {
            call: "W9XYZ".into(),
            grid: "EN37".into(),
            mode: "FT8".into(),
            report_sent: "-11".into(),
            report_received: "+02".into(),
            start: Utc::from_unix_ms(1_798_675_200_000),
            end: Utc::from_unix_ms(1_798_675_260_000),
            freq_hz: 14_075_234,
            band: "20m".into(),
            my_call: "K1ABC".into(),
            my_grid: "FN42".into(),
            tx_power: String::new(),
            comment: String::new(),
            my_park: "US-1234".into(),
        };
        Logbook::new(log.clone()).add(&q).unwrap();
        let before = std::fs::read(&log).unwrap();
        let contacts = [(q.clone(), q.to_adif()), (q.clone(), q.to_adif())];
        export(&contacts, &file, &log).unwrap();
        assert_eq!(Logbook::new(file).contacts().unwrap(), contacts);
        assert!(export(&contacts, &log, &log).is_err());
        assert!(export(&contacts, &folder.join("./log.adi"), &log).is_err());
        assert_eq!(std::fs::read(&log).unwrap(), before, "the log is untouched");
        std::fs::remove_dir_all(folder).unwrap();
    }
}
