//! Works several contacts at once, each with its own state, so a slow one does
//! not hold up the others. Their messages go out together as separate signals.
//!
//! Stations beyond the number of signals wait in a queue. After calling CQ,
//! everyone who answers is worked, and CQ resumes when nobody is left, until
//! the operator stops it. Without CQ, transmitting ends with the last contact.
//!
//! Auto answer works everyone who calls us, and calls stations that are calling
//! CQ, strongest first, whenever there is room, until it is switched off.
//! Stations calling CQ POTA have their own switch, which works alone, with auto
//! answer, and in CQ mode. If they answer someone else first, we wait for them.
//! With it on, everyone who calls us is worked too.

use std::collections::HashSet;

use crate::message::{Parsed, Payload, base_call, parse};

/// The most signals in one transmission, as in WSJT-X's Fox mode.
pub const MAX_SIGNALS: usize = 5;
/// Give up after sending the same message this many times without progress.
const MAX_TRIES: u32 = 6;
/// The same, while others are waiting.
const MAX_TRIES_BUSY: u32 = 3;
/// Forget a waiting station that has not been heard for this long.
const QUEUE_MS: u64 = 3 * 60_000;
/// After this long, stations we can only work in the other periods get a turn.
const FAIR_MS: u64 = 2 * 60_000;
/// Give up after this long without progress or operator action, except in CQ mode.
const WATCHDOG_MS: u64 = 6 * 60_000;
/// Auto answer: leave a station that did not reply alone for this long.
const TRY_AGAIN_MS: u64 = 5 * 60_000;
/// Auto answer: after this long in the same periods, the stations in the others,
/// which we cannot hear while transmitting, get their turn.
const TURN_MS: u64 = 5 * 60_000;
/// Auto answer: what may follow CQ when the call is for anyone. Other words ask
/// for certain places, such as DX or EU, or for a contest exchange.
const FOR_ANYONE: [&str; 8] = ["", "POTA", "SOTA", "WWFF", "IOTA", "BOTA", "LOTA", "QRP"];
/// Lowest audio frequency to transmit on.
const LOWEST_HZ: u32 = 200;

/// One decoded message.
#[derive(Clone, Debug)]
pub struct Heard {
    pub message: String,
    pub snr_db: i32,
    pub freq_hz: u32,
    /// The decoder was not sure of it.
    pub doubtful: bool,
}

/// A completed contact, ready to log.
#[derive(Clone, Debug, PartialEq)]
pub struct Finished {
    pub call: String,
    pub grid: String,
    pub report_sent: Option<i32>,
    pub report_received: Option<i32>,
    pub start_ms: u64,
    pub end_ms: u64,
    /// The audio frequency we used.
    pub tx_hz: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Log(Finished),
    /// Transmitting has been switched off, and why.
    Stopped(String),
    /// Something the operator should know; transmitting goes on.
    Note(String),
}

/// One of the messages to send together.
#[derive(Clone, Debug, PartialEq)]
pub struct Signal {
    pub text: String,
    pub freq_hz: u32,
}

/// Our next message to the other station.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Call,
    Report,
    RogerReport,
    Rr73,
    Bye,
}

#[derive(Clone, Debug)]
struct Contact {
    call: String,
    grid: String,
    snr_db: i32,
    /// Where we hear them.
    freq_hz: u32,
    /// Where to transmit; 0 for the operator's choice.
    want_hz: u32,
    /// Where we do transmit, once started. It does not change after that.
    tx_hz: u32,
    step: Step,
    /// False when we are waiting to see if our RR73 was received.
    due: bool,
    /// The report, once we have sent it. Later messages repeat the same value.
    sent: Option<i32>,
    received: Option<i32>,
    start_ms: u64,
    logged: bool,
    /// Selected from the list: if they answer someone else, wait for them.
    selected: bool,
    /// We chose to call them, so they can make way for a station calling us.
    picked: bool,
    /// They called CQ POTA, and we chose to call them.
    pota: bool,
    tries: u32,
    active_ms: u64,
    /// Latest period in which they answered us.
    answered: Option<u64>,
}

/// A station to be worked later.
#[derive(Clone, Debug)]
struct Waiting {
    contact: Contact,
    /// The periods in which we must transmit to them.
    parity: u64,
    /// They are free to answer us, as far as we know.
    ready: bool,
    heard_ms: u64,
    since_ms: u64,
}

/// A station calling CQ.
#[derive(Clone, Debug)]
struct Calling {
    call: String,
    /// What followed CQ, such as "POTA".
    tag: String,
    grid: String,
    heard: Heard,
}

/// A contact in progress, for the screen.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Working {
    pub call: String,
    pub grid: String,
    pub tx_hz: u32,
    /// The message that will be sent next.
    pub next: String,
    /// Times it has been sent.
    pub tries: u32,
    pub logged: bool,
}

/// What to show the operator.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub enabled: bool,
    pub contacts: Vec<Working>,
    /// Stations waiting to be worked, in order.
    pub waiting: Vec<String>,
    /// Goes back to calling CQ when nobody is left.
    pub cq_mode: bool,
    /// Calling stations that call CQ.
    pub auto: bool,
    /// Calling stations that call CQ POTA.
    pub pota: bool,
    /// The CQ message, in CQ mode.
    pub cq: String,
    /// We transmit in periods 0, 2, 4... of the minute, not 1, 3, 5...
    pub first: bool,
}

/// Decides what to send in each of our periods.
#[derive(Clone, Debug)]
pub struct Engine {
    my_call: String,
    my_grid: String,
    period_ms: u64,
    /// How many contacts to work at once.
    signals: usize,
    /// The operator's transmit frequency, used for CQ.
    cq_hz: u32,
    highest_hz: u32,
    enabled: bool,
    cq_mode: bool,
    /// The parity to call CQ in.
    cq_parity: u64,
    /// What follows CQ, such as "POTA"; may be empty.
    cq_tag: String,
    /// Call stations that are calling CQ.
    auto: bool,
    /// Call stations that are calling CQ POTA.
    pota: bool,
    /// Stations calling CQ to anyone in the latest even and odd periods that we heard.
    calling: [(u64, Vec<Calling>); 2],
    /// Stations not to call again yet: worked recently on this band. None if
    /// that is not known; then we call nobody by ourselves.
    worked: Option<HashSet<String>>,
    /// Stations that did not reply to auto answer, and when we gave up.
    silent: Vec<(String, u64)>,
    /// Since when auto answer has transmitted in the same periods.
    turn_ms: Option<u64>,
    /// The parity whose turn it is, if there is anyone to work in it.
    prefer: Option<u64>,
    contacts: Vec<Contact>,
    queue: Vec<Waiting>,
    /// Earlier contacts on this band, in case a station missed our last
    /// message, and so that none is logged twice.
    past: Vec<Contact>,
    /// Stations the operator does not want to work.
    dropped: Vec<String>,
    /// We transmit in periods whose number leaves this remainder modulo 2.
    parity: u64,
    /// What is being transmitted, since later decodes may change a contact
    /// before the transmission ends: station, step and report.
    on_air: Vec<(String, Step, i32)>,
}

impl Contact {
    fn new(call: &str, h: &Heard, grid: &str, step: Step, now_ms: u64) -> Contact {
        Contact {
            call: call.into(),
            grid: grid.into(),
            snr_db: h.snr_db,
            freq_hz: h.freq_hz,
            want_hz: h.freq_hz,
            tx_hz: 0,
            step,
            due: true,
            sent: None,
            received: None,
            start_ms: now_ms,
            logged: false,
            selected: false,
            picked: false,
            pota: false,
            tries: 0,
            active_ms: now_ms,
            answered: None,
        }
    }

    /// In the queue: they called us, rather than being chosen by the operator.
    fn is_caller(&self) -> bool {
        !self.selected && self.answered.is_some()
    }

    fn is(&self, call: &str) -> bool {
        base_call(&self.call) == base_call(call)
    }

    /// What to send in answer to this, if anything.
    fn reply_to(&mut self, payload: Payload) -> Option<Step> {
        match payload {
            // They may not have heard the report we already sent.
            Payload::Call => Some(Step::Report),
            Payload::Report(n) => {
                self.received = Some(n);
                Some(Step::RogerReport)
            }
            Payload::RogerReport(n) => {
                self.received = Some(n);
                Some(Step::Rr73)
            }
            Payload::Rrr | Payload::Rr73 => self.sent.map(|_| Step::Bye),
            Payload::Bye | Payload::Other => None,
        }
    }

    fn hear(&mut self, h: &Heard, grid: &str) {
        self.snr_db = h.snr_db;
        self.freq_hz = h.freq_hz;
        self.due = true;
        if !grid.is_empty() {
            self.grid = grid.into();
        }
    }
}

/// Can this callsign be sent in full in every message? Others, such as
/// W1AW/5LA, must be sent in the short form that messages show in brackets.
pub fn is_standard(call: &str) -> bool {
    let c = call.strip_suffix("/P").or_else(|| call.strip_suffix("/R")).unwrap_or(call).as_bytes();
    let Some(digit) = c.iter().rposition(u8::is_ascii_digit) else { return false };
    let (prefix, letters) = (&c[..digit], &c[digit + 1..]);
    (1..=2).contains(&prefix.len())
        && prefix.iter().any(u8::is_ascii_uppercase)
        && prefix.iter().all(u8::is_ascii_alphanumeric)
        && letters.len() <= 3
        && letters.iter().all(u8::is_ascii_uppercase)
}

/// Is a station that sends this about to be free?
fn is_free(p: &Parsed) -> bool {
    p.cq || matches!(p.payload, Payload::Rr73 | Payload::Bye)
}

impl Engine {
    pub fn new(period_ms: u64) -> Engine {
        Engine {
            my_call: String::new(),
            my_grid: String::new(),
            period_ms,
            signals: 1,
            cq_hz: 1500,
            highest_hz: 2900,
            enabled: false,
            cq_mode: false,
            cq_parity: 0,
            cq_tag: String::new(),
            auto: false,
            pota: false,
            calling: Default::default(),
            worked: Some(HashSet::new()),
            silent: Vec::new(),
            turn_ms: None,
            prefer: None,
            contacts: Vec::new(),
            queue: Vec::new(),
            past: Vec::new(),
            dropped: Vec::new(),
            parity: 0,
            on_air: Vec::new(),
        }
    }

    /// Set who we are and the length of a period. Stops if anything changed.
    pub fn configure(&mut self, my_call: &str, my_grid: &str, period_ms: u64) {
        let my_grid = my_grid.get(..4).unwrap_or("");
        if (self.my_call.as_str(), self.my_grid.as_str(), self.period_ms) != (my_call, my_grid, period_ms) {
            let (signals, cq_hz, highest_hz) = (self.signals, self.cq_hz, self.highest_hz);
            *self = Engine { my_call: my_call.into(), my_grid: my_grid.into(), signals, cq_hz, highest_hz, ..Engine::new(period_ms) };
        }
    }

    /// Set how many contacts to work at once, where to call CQ, and the highest
    /// frequency a signal may start at. Contacts in progress are not affected.
    pub fn set_signals(&mut self, signals: usize, cq_hz: u32, highest_hz: u32) {
        self.signals = signals.clamp(1, MAX_SIGNALS);
        self.cq_hz = cq_hz;
        self.highest_hz = highest_hz.max(LOWEST_HZ);
    }

    pub fn status(&self) -> Status {
        let working = |c: &Contact| Working {
            call: c.call.clone(),
            grid: c.grid.clone(),
            tx_hz: c.tx_hz,
            next: self.message(c),
            tries: c.tries,
            logged: c.logged,
        };
        Status {
            enabled: self.enabled,
            contacts: self.contacts.iter().map(working).collect(),
            waiting: self.queue.iter().map(|w| w.contact.call.clone()).collect(),
            cq_mode: self.cq_mode,
            auto: self.auto,
            pota: self.pota,
            cq: if self.cq_mode { self.cq_message() } else { String::new() },
            first: self.parity == 0,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The station the decoder should try hardest to hear: its callsign, its
    /// frequency, and how far the contact has got, 0 to 5 as WSJT-X counts it.
    pub fn focus(&self) -> Option<(&str, u32, u8)> {
        self.contacts.iter().max_by_key(|c| c.tries).map(|c| (c.call.as_str(), c.freq_hz, c.step as u8 + 1))
    }

    /// Call CQ in even or odd periods and work everyone who answers, until
    /// the operator stops it. Contacts already in progress go on. `tag` goes
    /// after CQ, as in "CQ POTA"; it may be empty.
    pub fn call_cq(&mut self, first: bool, tag: &str, now_ms: u64) -> Result<(), String> {
        self.check_ready()?;
        if !tag.is_empty() && !is_standard(&self.my_call) {
            return Err(format!("FT8 cannot send CQ {tag} with a special callsign"));
        }
        self.cq_tag = tag.into();
        self.start_afresh();
        self.dropped.clear();
        self.cq_mode = true;
        self.cq_parity = u64::from(!first);
        if self.contacts.is_empty() {
            self.parity = self.cq_parity;
        }
        self.enable(now_ms);
        Ok(())
    }

    /// Reply at once to a message the operator chose, heard in the given
    /// period, along with any contacts in progress.
    pub fn answer(&mut self, period: u64, heard: &Heard, now_ms: u64) -> Result<(), String> {
        self.check_ready()?;
        let p = parse(&heard.message);
        self.check_station(&p)?;
        // Choosing a station we are already working continues that contact.
        let known = self.contacts.iter().position(|c| c.is(&p.from)).map(|i| self.contacts.remove(i));
        self.start_afresh();
        self.dropped.retain(|c| *c != p.from);
        self.queue.retain(|w| !w.contact.is(&p.from));
        let to_me = self.is_me(&p.to);
        if let Some(mut c) = known {
            (c.due, c.tries, c.active_ms, c.picked, c.pota) = (true, 0, now_ms, false, false);
            if self.contacts.is_empty() {
                self.parity = (period + 1) % 2;
            }
            self.contacts.push(c);
            self.enable(now_ms);
            if to_me {
                let i = self.contacts.len() - 1;
                self.advance(i, p.payload, heard, &p.grid, now_ms);
            }
            return Ok(());
        }
        let mut contact = Contact::new(&p.from, heard, &p.grid, Step::Call, now_ms);
        if to_me {
            contact.step = contact.reply_to(p.payload).unwrap_or(Step::Call);
        } else {
            contact.want_hz = 0;
        }
        self.queue.insert(0, Waiting { contact, parity: (period + 1) % 2, ready: true, heard_ms: now_ms, since_ms: now_ms });
        self.enable(now_ms);
        self.fill(now_ms, None);
        Ok(())
    }

    /// Work all these stations, each heard in the given period, on their own
    /// frequencies. As many as possible are called together; the rest wait.
    pub fn work(&mut self, list: &[(u64, Heard)], now_ms: u64) -> Result<(), String> {
        self.check_ready()?;
        let mut new = Vec::new();
        let mut problem = None;
        for (period, h) in list {
            let p = parse(&h.message);
            if let Err(why) = self.check_station(&p) {
                problem = Some(why);
                continue;
            }
            let mut contact = Contact::new(&p.from, h, &p.grid, Step::Call, now_ms);
            contact.selected = true;
            let to_me = self.is_me(&p.to);
            if to_me {
                contact.step = contact.reply_to(p.payload).unwrap_or(Step::Call);
            }
            // If we last heard them a while ago, wait until we hear them again.
            let recent = now_ms.saturating_sub(period * self.period_ms) < 4 * self.period_ms;
            let ready = recent && (to_me || is_free(&p));
            new.push(Waiting { contact, parity: (period + 1) % 2, ready, heard_ms: now_ms, since_ms: now_ms });
        }
        if let (true, Some(why)) = (new.is_empty(), problem) {
            return Err(why);
        }
        self.start_afresh();
        for w in new {
            self.dropped.retain(|c| *c != w.contact.call);
            let known = self.contacts.iter().chain(self.queue.iter().map(|w| &w.contact)).any(|c| c.is(&w.contact.call));
            if !known {
                self.queue.push(w);
            }
        }
        self.enable(now_ms);
        self.fill(now_ms, None);
        Ok(())
    }

    /// Switch auto answer on or off. Contacts in progress go on either way.
    pub fn set_auto(&mut self, on: bool, now_ms: u64) -> Result<Vec<Event>, String> {
        if !on {
            self.auto = false;
            return Ok(self.check_idle("Auto answer is off").into_iter().collect());
        }
        self.start_choosing(now_ms)?;
        self.auto = true;
        Ok(Vec::new())
    }

    /// Switch working stations that call CQ POTA on or off, in the same way.
    pub fn set_pota(&mut self, on: bool, now_ms: u64) -> Result<Vec<Event>, String> {
        if !on {
            self.pota = false;
            self.queue.retain(|w| !w.contact.pota);
            return Ok(self.check_idle("Auto work POTA is off").into_iter().collect());
        }
        self.start_choosing(now_ms)?;
        self.pota = true;
        Ok(Vec::new())
    }

    fn start_choosing(&mut self, now_ms: u64) -> Result<(), String> {
        self.check_ready()?;
        self.start_afresh();
        self.silent.clear();
        (self.turn_ms, self.prefer) = (None, None);
        self.enable(now_ms);
        Ok(())
    }

    /// Whether we may call stations by ourselves, so that [`Engine::set_worked`]
    /// must be kept up to date.
    pub fn chooses(&self) -> bool {
        self.auto || self.pota
    }

    /// Stations worked recently on this band, which are left alone, if known.
    pub fn set_worked(&mut self, calls: Option<HashSet<String>>) {
        self.worked = calls;
    }

    /// Switch transmitting on again for the current contacts, or CQ.
    pub fn resume(&mut self, now_ms: u64) -> Result<(), String> {
        self.check_ready()?;
        if self.contacts.is_empty() && self.queue.is_empty() && !self.cq_mode {
            return Err("Double-click a station, or call CQ".into());
        }
        self.enable(now_ms);
        Ok(())
    }

    /// Stop transmitting, keeping the contacts so they can be resumed or logged.
    pub fn stop(&mut self) {
        self.enabled = false;
        (self.auto, self.pota) = (false, false);
    }

    /// Stop and forget everything, for example after changing band.
    pub fn clear(&mut self) {
        self.stop();
        self.cq_mode = false;
        self.contacts.clear();
        self.queue.clear();
        self.past.clear();
        self.dropped.clear();
        self.calling = Default::default();
    }

    /// Log a contact in progress now, complete or not.
    pub fn log_now(&mut self, call: &str, now_ms: u64) -> Option<Finished> {
        let c = self.contacts.iter_mut().find(|c| c.call == call && !c.logged)?;
        c.logged = true;
        Some(finished(c, now_ms))
    }

    /// Stop working one station, and ignore it if it calls again.
    pub fn drop_station(&mut self, call: &str) -> Vec<Event> {
        self.contacts.retain(|c| c.call != call);
        self.queue.retain(|w| w.contact.call != call);
        self.dropped.push(call.into());
        self.check_idle("No stations left").into_iter().collect()
    }

    /// Take in the messages decoded from one period.
    pub fn heard(&mut self, period: u64, list: &[Heard], now_ms: u64) -> Vec<Event> {
        let mut events = Vec::new();
        // A station can send to several others at once, as we do. If it is
        // answering us, the rest does not matter.
        let parsed: Vec<Parsed> = list.iter().map(|h| parse(&h.message)).collect();
        let answers_me: Vec<String> = parsed.iter().filter(|p| self.is_me(&p.to)).map(|p| p.from.clone()).collect();
        let calling = &mut self.calling[(period % 2) as usize];
        if calling.0 != period {
            *calling = (period, Vec::new());
        }
        for (h, p) in list.iter().zip(&parsed).filter(|(h, p)| p.cq && !h.doubtful && !p.from.is_empty()) {
            if !FOR_ANYONE.contains(&p.cq_tag.as_str()) {
                continue;
            }
            // Later passes of the decoder repeat what the earlier ones found.
            calling.1.retain(|c| c.call != p.from);
            calling.1.push(Calling { call: p.from.clone(), tag: p.cq_tag.clone(), grid: p.grid.clone(), heard: h.clone() });
        }
        for (h, p) in list.iter().zip(&parsed) {
            if !self.enabled {
                return events;
            }
            if p.from.is_empty() || self.is_me(&p.from) || self.dropped.contains(&p.from) {
                continue;
            }
            // Earlier passes of the decoder may have reported the answer.
            let known = self.contacts.iter().chain(self.queue.iter().map(|w| &w.contact));
            let answered = answers_me.contains(&p.from) || known.into_iter().any(|c| c.is(&p.from) && c.answered == Some(period));
            if answered && !self.is_me(&p.to) {
                continue;
            }
            let Some(i) = self.contacts.iter().position(|c| c.is(&p.from)) else {
                if !h.doubtful {
                    self.queue_up(p, h, period, now_ms);
                }
                continue;
            };
            // Messages from our own periods are not replies to us.
            if period % 2 == self.parity {
                continue;
            }
            if self.is_me(&p.to) {
                self.contacts[i].answered = Some(period);
                events.extend(self.advance(i, p.payload, h, &p.grid, now_ms));
            } else if !p.to.is_empty() && self.contacts[i].step == Step::Call && !h.doubtful {
                let c = &self.contacts[i];
                let wait = c.selected || c.pota;
                if wait && is_free(p) {
                    continue; // they are finishing with someone, so go on calling
                }
                // Calling would now interfere with their contact.
                let why = format!("{} answered {}", c.call, p.to);
                if wait {
                    let mut contact = self.contacts.remove(i);
                    contact.answered = None;
                    self.queue.push(Waiting { contact, parity: self.parity, ready: false, heard_ms: now_ms, since_ms: now_ms });
                    events.push(Event::Note(format!("{why}; waiting for them to finish")));
                } else {
                    events.push(self.give_up(i, why));
                }
            }
        }
        if self.enabled {
            events.extend(self.fill(now_ms, Some(period)));
        }
        events
    }

    /// A station that we are not working now was heard.
    fn queue_up(&mut self, p: &Parsed, h: &Heard, period: u64, now_ms: u64) {
        let waiting = self.queue.iter().position(|w| w.contact.is(&p.from));
        let parity = (period + 1) % 2;
        if !self.is_me(&p.to) {
            let Some(i) = waiting else { return };
            if self.queue[i].contact.step == Step::Call {
                let w = &mut self.queue[i];
                (w.ready, w.heard_ms, w.parity) = (is_free(p), now_ms, parity);
                w.contact.hear(h, &p.grid);
                if w.contact.want_hz != 0 {
                    w.contact.want_hz = h.freq_hz;
                }
            } else {
                self.queue.remove(i); // they called us, but have moved on
            }
            return;
        }
        if !is_standard(&p.from) && !is_standard(&self.my_call) {
            return;
        }
        let mut contact = if let Some(i) = waiting {
            self.queue[i].contact.clone()
        } else {
            let past = self.past.iter().find(|c| c.is(&p.from));
            // Unless calling CQ or choosing stations, only those we have called are
            // of interest.
            if past.is_none() && !self.cq_mode && !self.chooses() {
                return;
            }
            match (p.payload, past) {
                (Payload::Call | Payload::Report(_), _) => {
                    let mut c = Contact::new(&p.from, h, "", Step::Report, now_ms);
                    c.logged = past.is_some_and(|p| p.logged);
                    c
                }
                // They missed our last message, or we gave up too soon.
                (Payload::RogerReport(_) | Payload::Rrr | Payload::Rr73, Some(c)) if c.sent.is_some() => c.clone(),
                _ => return,
            }
        };
        let Some(step) = contact.reply_to(p.payload) else { return };
        contact.step = step;
        contact.tries = 0;
        contact.want_hz = h.freq_hz;
        contact.answered = Some(period);
        contact.hear(h, &p.grid);
        match waiting {
            Some(i) => {
                let w = &mut self.queue[i];
                (w.contact, w.parity, w.ready, w.heard_ms) = (contact, parity, true, now_ms);
            }
            None => self.queue.push(Waiting { contact, parity, ready: true, heard_ms: now_ms, since_ms: now_ms }),
        }
    }

    /// Start waiting stations while there is room. `period` is the one just
    /// decoded, if that is why we are here.
    fn fill(&mut self, now_ms: u64, period: Option<u64>) -> Vec<Event> {
        let mut events = Vec::new();
        self.queue.retain(|w| {
            let keep = now_ms.saturating_sub(w.heard_ms) <= QUEUE_MS;
            if !keep {
                events.push(Event::Note(format!("{} was not heard again", w.contact.call)));
            }
            keep
        });
        // First those the operator chose, in order, then callers by strength, then
        // those in parks who were busy.
        self.queue.sort_by_key(|w| match &w.contact {
            c if c.is_caller() => (1, -c.snr_db),
            c if c.pota => (2, -c.snr_db),
            _ => (0, 0),
        });
        while self.contacts.len() < self.signals {
            let other = |w: &Waiting| w.parity != self.parity;
            let next = if self.contacts.is_empty() {
                self.queue.iter().position(|w| w.ready)
            } else if self.queue.iter().any(|w| w.ready && other(w) && now_ms.saturating_sub(w.since_ms) > FAIR_MS) {
                None // let these finish, then change periods
            } else {
                self.queue.iter().position(|w| w.ready && !other(w))
            };
            let Some(i) = next else { break };
            let Waiting { contact: mut c, parity, .. } = self.queue.remove(i);
            if self.contacts.is_empty() {
                self.parity = parity;
            }
            if c.sent.is_none() {
                c.start_ms = now_ms;
            }
            c.tx_hz = self.free_near(if c.tx_hz != 0 { c.tx_hz } else { c.want_hz });
            (c.active_ms, c.answered) = (now_ms, period);
            self.contacts.push(c);
        }
        if self.contacts.is_empty() && self.cq_mode {
            self.parity = self.cq_parity;
        }
        events
    }

    /// Stop calling stations that have not replied, as needed for those who are
    /// calling us in the same periods.
    fn make_way(&mut self) {
        let callers = self.queue.iter().filter(|w| w.ready && w.parity == self.parity && w.contact.is_caller()).count();
        while self.contacts.len() + callers > self.signals {
            let silent = self.contacts.iter().enumerate().filter(|(_, c)| c.picked && c.step == Step::Call);
            let Some((i, _)) = silent.max_by_key(|(_, c)| (c.tries, -c.snr_db)) else { break };
            self.contacts.remove(i);
        }
    }

    /// Stations we may call by ourselves, heard in this period, strongest first:
    /// with auto answer, and those calling CQ POTA if that is on.
    fn candidates(&self, period: u64, now_ms: u64) -> Vec<Calling> {
        let (heard_in, list) = &self.calling[(period % 2) as usize];
        let Some(worked) = self.worked.as_ref().filter(|_| self.chooses() && *heard_in == period) else { return Vec::new() };
        let known = |call: &str| self.contacts.iter().chain(self.queue.iter().map(|w| &w.contact)).any(|c| c.is(call));
        let silent = |call: &str| self.silent.iter().any(|(c, at)| c == call && now_ms.saturating_sub(*at) < TRY_AGAIN_MS);
        let mut list: Vec<Calling> = list
            .iter()
            .filter(|c| if c.tag == "POTA" { self.pota } else { self.auto })
            .filter(|c| !worked.contains(&c.call) && !self.dropped.contains(&c.call) && !known(&c.call) && !silent(&c.call))
            .filter(|c| !self.is_me(&c.call) && (is_standard(&c.call) || is_standard(&self.my_call)))
            .cloned()
            .collect();
        list.sort_by_key(|c| std::cmp::Reverse(c.heard.snr_db));
        list
    }

    /// While only choosing stations, we are free to transmit in either period.
    fn either_period(&self) -> bool {
        self.chooses() && !self.cq_mode && self.contacts.is_empty()
    }

    /// Start calling the strongest stations that were calling CQ in the last
    /// period, while there is room.
    fn pick(&mut self, now_ms: u64) {
        let period = now_ms / self.period_ms;
        if !self.chooses() || period == 0 {
            return;
        }
        let turn_over = self.turn_ms.is_none_or(|t| now_ms.saturating_sub(t) > TURN_MS);
        let found = self.candidates(period - 1, now_ms);
        if self.either_period() {
            if !turn_over && period % 2 != self.parity {
                return; // stay in the same periods for now
            }
            if turn_over && self.turn_ms.is_some() {
                self.prefer = Some(1 - self.parity);
            }
            if found.is_empty() {
                self.turn_ms = None;
                return;
            }
            if turn_over {
                // Start with the strongest of all, whichever period they use,
                // unless the other side has waited for its turn.
                let best = |list: &[Calling]| list.first().map(|c| c.heard.snr_db);
                let other = period.saturating_sub(2);
                let others = self.candidates(other, now_ms);
                let wait = match self.prefer {
                    Some(side) => side != period % 2 && !others.is_empty(),
                    None => best(&others) > best(&found),
                };
                if self.calling[(other % 2) as usize].0 != other || wait {
                    return;
                }
                (self.turn_ms, self.prefer) = (None, None);
            }
            self.parity = period % 2;
        } else if period % 2 != self.parity || (!self.cq_mode && turn_over && self.turn_ms.is_some()) {
            return; // let these finish, then compare
        }
        // Stations that we can only work in the other periods get a turn, at once
        // if they are calling us.
        let waited = |w: &Waiting| w.contact.is_caller() || now_ms.saturating_sub(w.since_ms) > FAIR_MS;
        if self.queue.iter().any(|w| w.ready && w.parity != self.parity && waited(w)) {
            return;
        }
        for c in found.into_iter().take(self.signals.saturating_sub(self.contacts.len())) {
            let mut contact = Contact::new(&c.call, &c.heard, &c.grid, Step::Call, now_ms);
            contact.tx_hz = self.free_near(contact.want_hz);
            contact.picked = true;
            contact.pota = c.tag == "POTA";
            self.turn_ms.get_or_insert(now_ms);
            self.contacts.push(contact);
        }
    }

    /// The frequency nearest to the one wanted that does not overlap a signal
    /// we are already sending.
    fn free_near(&self, wanted: u32) -> u32 {
        // An FT8 signal is 50 Hz wide, and FT4 83 Hz.
        let apart = if self.period_ms < 10_000 { 100 } else { 60 };
        let wanted = if wanted == 0 { self.cq_hz } else { wanted }.clamp(LOWEST_HZ, self.highest_hz);
        let free = |f: &u32| (LOWEST_HZ..=self.highest_hz).contains(f) && self.contacts.iter().all(|c| c.tx_hz.abs_diff(*f) >= apart);
        (0..self.highest_hz).flat_map(|d| [wanted + d, wanted.saturating_sub(d)]).find(free).unwrap_or(wanted)
    }

    /// Put a contact away, in case that station calls again.
    fn retire(&mut self, i: usize) {
        let c = self.contacts.remove(i);
        self.past.retain(|p| p.call != c.call);
        self.past.push(c);
    }

    /// Unless transmitting is already on, forget what was left from before.
    fn start_afresh(&mut self) {
        if !self.enabled {
            while !self.contacts.is_empty() {
                self.retire(0);
            }
            self.queue.clear();
            self.cq_mode = false;
        }
    }

    /// Contact `i` is not working out.
    fn give_up(&mut self, i: usize, why: String) -> Event {
        if !self.cq_mode && !self.chooses() && self.contacts.len() == 1 && self.queue.is_empty() {
            // Keep it, so the operator can resume or log it.
            self.stop();
            return Event::Stopped(why);
        }
        self.retire(i);
        Event::Note(why)
    }

    /// Whether we already know what to send after this period, so there is no
    /// need to wait for the decoder's last pass.
    pub fn answered(&self, period: u64) -> bool {
        let all = !self.contacts.is_empty() && self.contacts.iter().all(|c| c.answered == Some(period));
        // With room for more, another caller may still be found.
        all && (self.contacts.len() >= self.signals || (!self.cq_mode && !self.chooses() && self.queue.is_empty()))
    }

    pub fn is_our_period(&self, period: u64) -> bool {
        self.enabled && (period % 2 == self.parity || self.either_period())
    }

    /// The messages to send together now, or none. Call once at the start of
    /// each of our periods, then [`Engine::sent`] after they have been sent.
    pub fn next(&mut self, now_ms: u64) -> (Vec<Signal>, Vec<Event>) {
        let mut events = Vec::new();
        self.on_air.clear();
        // With room for them, nobody has to make way.
        let full = self.contacts.len() >= self.signals;
        let others = full && !self.candidates((now_ms / self.period_ms).saturating_sub(1), now_ms).is_empty();
        let limit = if others || self.queue.iter().any(|w| w.ready) { MAX_TRIES_BUSY } else { MAX_TRIES };
        for i in (0..self.contacts.len()).rev() {
            if !self.enabled {
                break;
            }
            let c = &self.contacts[i];
            // Get back to CQ soon if a station that we chose does not reply.
            let limit = if self.cq_mode && c.step == Step::Call && !c.selected { MAX_TRIES_BUSY } else { limit };
            if !c.due {
                // Nobody asked for our RR73 again, so the contact is complete.
                events.extend(self.finish(i));
            } else if c.tries >= limit {
                let why = format!("No reply from {}", c.call);
                let call = c.call.clone();
                self.silent.retain(|s| s.0 != call);
                self.silent.push((call, now_ms));
                events.push(self.give_up(i, why));
            } else if !self.cq_mode && now_ms.saturating_sub(c.active_ms) > WATCHDOG_MS {
                let why = format!("No progress with {} in {} minutes", c.call, WATCHDOG_MS / 60_000);
                events.push(self.give_up(i, why));
            }
        }
        if self.enabled {
            self.make_way();
            events.extend(self.fill(now_ms, None));
            self.pick(now_ms);
            events.extend(self.check_idle("No stations left"));
        }
        // The next stations may need us in the other periods.
        if !self.is_our_period(now_ms / self.period_ms) {
            return (Vec::new(), events);
        }
        let mut signals: Vec<Signal> =
            self.contacts.iter().map(|c| Signal { text: self.message(c), freq_hz: c.tx_hz }).collect();
        if signals.is_empty() && self.cq_mode {
            signals.push(Signal { text: self.cq_message(), freq_hz: self.cq_hz });
        }
        self.on_air = self.contacts.iter().map(|c| (c.call.clone(), c.step, report_value(c))).collect();
        if !signals.is_empty() {
            // We cannot hear these while transmitting, so do not forget them.
            for w in self.queue.iter_mut().filter(|w| w.ready && w.parity != self.parity) {
                w.heard_ms = now_ms;
            }
        }
        (signals, events)
    }

    /// The messages from [`Engine::next`] were transmitted.
    pub fn sent(&mut self, now_ms: u64) -> Vec<Event> {
        let mut events = Vec::new();
        for (call, step, report) in std::mem::take(&mut self.on_air) {
            let Some(i) = self.contacts.iter().position(|c| c.call == call) else { continue };
            let c = &mut self.contacts[i];
            if matches!(step, Step::Report | Step::RogerReport) {
                c.sent = Some(report);
            }
            if c.step != step {
                continue; // a late decode has already moved this contact on
            }
            c.tries += 1;
            match step {
                Step::Rr73 => {
                    c.due = false;
                    events.extend(log(c, now_ms));
                }
                Step::Bye => events.extend(self.finish(i)),
                _ => {}
            }
        }
        if self.enabled {
            events.extend(self.fill(now_ms, None)); // or return to the CQ periods
        }
        events
    }

    fn check_ready(&self) -> Result<(), String> {
        if self.my_call.is_empty() || self.my_grid.is_empty() {
            return Err("Enter your callsign and grid in Settings first".into());
        }
        Ok(())
    }

    /// Can we work the station that sent this?
    fn check_station(&self, p: &Parsed) -> Result<(), String> {
        if p.from.is_empty() {
            return Err("That message does not show who sent it".into());
        }
        if self.is_me(&p.from) {
            return Err("That is your own callsign".into());
        }
        if !is_standard(&p.from) && !is_standard(&self.my_call) {
            return Err("FT8 cannot carry two special callsigns in one contact".into());
        }
        Ok(())
    }

    fn enable(&mut self, now_ms: u64) {
        if !self.enabled {
            self.enabled = true;
            self.on_air.clear();
            for c in &mut self.contacts {
                (c.due, c.tries, c.active_ms, c.answered) = (true, 0, now_ms, None);
            }
            for w in &mut self.queue {
                w.since_ms = now_ms;
            }
        }
    }

    /// Contact `i` is complete.
    fn finish(&mut self, i: usize) -> Option<Event> {
        self.retire(i);
        self.check_idle("Contact complete")
    }

    /// Unless calling CQ or choosing stations, switch off when there is nobody left to work.
    fn check_idle(&mut self, why: &str) -> Option<Event> {
        let idle = self.enabled && !self.cq_mode && !self.chooses() && self.contacts.is_empty() && self.queue.is_empty();
        idle.then(|| {
            self.stop();
            Event::Stopped(why.into())
        })
    }

    fn is_me(&self, call: &str) -> bool {
        !call.is_empty() && base_call(call) == base_call(&self.my_call)
    }

    /// Choose our next message from what the station of contact `i` just sent us.
    fn advance(&mut self, i: usize, payload: Payload, h: &Heard, grid: &str, now_ms: u64) -> Vec<Event> {
        let c = &mut self.contacts[i];
        if !grid.is_empty() {
            c.grid = grid.into();
        }
        let mut events = Vec::new();
        if payload == Payload::Bye && c.sent.is_some() {
            events.extend(log(c, now_ms));
            events.extend(self.finish(i));
            return events;
        }
        let Some(step) = c.reply_to(payload) else { return events };
        if step == Step::Bye {
            events.extend(log(c, now_ms));
        }
        c.hear(h, grid);
        if c.step != step {
            (c.step, c.tries, c.active_ms) = (step, 0, now_ms);
        }
        events
    }

    fn cq_message(&self) -> String {
        let me = &self.my_call;
        if !is_standard(me) {
            format!("CQ {me}")
        } else if self.cq_tag.is_empty() {
            format!("CQ {me} {}", self.my_grid)
        } else {
            format!("CQ {} {me} {}", self.cq_tag, self.my_grid)
        }
    }

    fn message(&self, c: &Contact) -> String {
        let me = &self.my_call;
        let him = if is_standard(&c.call) { c.call.clone() } else { format!("<{}>", c.call) };
        let n = report_value(c);
        if is_standard(me) {
            match c.step {
                Step::Call => format!("{him} {me} {}", self.my_grid),
                Step::Report => format!("{him} {me} {n:+03}"),
                Step::RogerReport => format!("{him} {me} R{n:+03}"),
                Step::Rr73 => format!("{him} {me} RR73"),
                Step::Bye => format!("{him} {me} 73"),
            }
        } else {
            match c.step {
                Step::Call => format!("<{}> {me}", c.call),
                Step::Report => format!("{him} <{me}> {n:+03}"),
                Step::RogerReport => format!("{him} <{me}> R{n:+03}"),
                Step::Rr73 => format!("<{}> {me} RR73", c.call),
                Step::Bye => format!("<{}> {me} 73", c.call),
            }
        }
    }
}

/// The report we give: fixed once sent, so the log matches what they heard.
fn report_value(c: &Contact) -> i32 {
    c.sent.unwrap_or(c.snr_db.clamp(-30, 30))
}

fn finished(c: &Contact, now_ms: u64) -> Finished {
    Finished {
        call: c.call.clone(),
        grid: c.grid.clone(),
        report_sent: c.sent,
        report_received: c.received,
        start_ms: c.start_ms,
        end_ms: now_ms,
        tx_hz: c.tx_hz,
    }
}

/// Log a contact once, and only when both reports were exchanged.
fn log(c: &mut Contact, now_ms: u64) -> Option<Event> {
    if c.logged || c.sent.is_none() || c.received.is_none() {
        return None;
    }
    c.logged = true;
    Some(Event::Log(finished(c, now_ms)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: u64 = 15_000;

    fn engine(call: &str, grid: &str) -> Engine {
        let mut e = Engine::new(P);
        e.configure(call, grid, P);
        e
    }

    /// The only message to send, if any.
    fn one(e: &mut Engine, now: u64) -> (Option<String>, Vec<Event>) {
        let (mut signals, events) = e.next(now);
        assert!(signals.len() <= 1, "{signals:?}");
        (signals.pop().map(|s| s.text), events)
    }

    /// What will be sent next, without sending it.
    fn upcoming(e: &Engine) -> String {
        let s = e.status();
        s.contacts.first().map_or(s.cq, |c| c.next.clone())
    }

    fn heard(message: &str, snr_db: i32) -> Heard {
        // Received messages show special callsigns without telling us more.
        Heard { message: message.into(), snr_db, freq_hz: 1000, doubtful: false }
    }

    /// Run two stations against each other. `lost` lists the periods whose
    /// transmission is not received. Returns what was sent, and each log.
    fn run(a: &mut Engine, b: &mut Engine, from: u64, periods: u64, lost: &[u64]) -> (Vec<String>, Vec<Finished>, Vec<Finished>) {
        let (mut sent, mut log_a, mut log_b) = (Vec::new(), Vec::new(), Vec::new());
        let keep = |events: Vec<Event>, log: &mut Vec<Finished>| {
            log.extend(events.into_iter().filter_map(|e| if let Event::Log(q) = e { Some(q) } else { None }));
        };
        for n in from..from + periods {
            let now = n * P;
            for a_sends in [true, false] {
                let (tx, rx, log_tx, log_rx) = if a_sends {
                    (&mut *a, &mut *b, &mut log_a, &mut log_b)
                } else {
                    (&mut *b, &mut *a, &mut log_b, &mut log_a)
                };
                if !tx.is_our_period(n) {
                    continue;
                }
                let (message, events) = one(tx, now);
                keep(events, log_tx);
                let Some(m) = message else { continue };
                keep(tx.sent(now), log_tx);
                if !lost.contains(&n) {
                    keep(rx.heard(n, &[heard(&m, if a_sends { -5 } else { -12 })], now), log_rx);
                }
                sent.push(m);
            }
        }
        (sent, log_a, log_b)
    }

    #[test]
    fn completes_a_contact_from_cq() {
        let (mut a, mut b) = (engine("K1ABC", "FN42ab"), engine("W9XYZ", "EN37"));
        a.call_cq(true, "", 0).unwrap();
        b.answer(0, &heard("CQ K1ABC FN42", -5), 0).unwrap();
        let (sent, log_a, log_b) = run(&mut a, &mut b, 1, 10, &[]);
        assert_eq!(
            sent,
            [
                "K1ABC W9XYZ EN37", "W9XYZ K1ABC -12", "K1ABC W9XYZ R-05", "W9XYZ K1ABC RR73", "K1ABC W9XYZ 73",
                "CQ K1ABC FN42", "CQ K1ABC FN42", "CQ K1ABC FN42"
            ]
        );
        assert_eq!(upcoming(&a), "CQ K1ABC FN42");
        assert!(a.enabled() && !b.enabled());
        let [qa, qb] = [&log_a[..], &log_b[..]].map(|l| {
            assert_eq!(l.len(), 1);
            &l[0]
        });
        assert_eq!((qa.call.as_str(), qa.grid.as_str(), qa.report_sent, qa.report_received), ("W9XYZ", "EN37", Some(-12), Some(-5)));
        assert_eq!((qb.call.as_str(), qb.grid.as_str(), qb.report_sent, qb.report_received), ("K1ABC", "FN42", Some(-5), Some(-12)));
    }

    #[test]
    fn completes_whichever_single_message_is_lost() {
        for lost in 1..=5 {
            let (mut a, mut b) = (engine("K1ABC", "FN42"), engine("W9XYZ", "EN37"));
            a.call_cq(true, "", 0).unwrap();
            b.answer(0, &heard("CQ K1ABC FN42", -5), 0).unwrap();
            let (sent, log_a, log_b) = run(&mut a, &mut b, 1, 20, &[lost]);
            assert_eq!((log_a.len(), log_b.len()), (1, 1), "lost {lost}: {sent:?}");
            assert!(sent.last().unwrap().starts_with("CQ") && !b.enabled(), "lost {lost}: {sent:?}");
        }
    }

    #[test]
    fn works_special_callsigns() {
        for (x, y) in [("W1AW/5LA", "W9XYZ"), ("K1ABC", "VP2E/W9XYZ"), ("K1ABC/P", "W9XYZ")] {
            let (mut a, mut b) = (engine(x, "FN42"), engine(y, "EN37"));
            a.call_cq(true, "", 0).unwrap();
            let cq = upcoming(&a);
            b.answer(0, &heard(&cq, -5), 0).unwrap();
            let (sent, log_a, log_b) = run(&mut a, &mut b, 1, 10, &[]);
            assert_eq!((log_a.len(), log_b.len()), (1, 1), "{sent:?}");
            assert_eq!((log_a[0].call.as_str(), log_b[0].call.as_str()), (y, x));
        }
        let mut a = engine("W1AW/5LA", "FN42");
        assert!(a.answer(0, &heard("CQ VP2E/W9XYZ", 0), 0).is_err());
    }

    #[test]
    fn gives_up() {
        // Nobody answers a direct call.
        let (mut a, mut b) = (engine("K1ABC", "FN42"), engine("W9XYZ", "EN37"));
        a.answer(0, &heard("CQ N0AA EN10", -5), 0).unwrap();
        let (sent, log, _) = run(&mut a, &mut b, 1, 40, &[]);
        assert_eq!(sent.len(), MAX_TRIES as usize);
        assert!(log.is_empty() && !a.enabled());
        // Nobody answers CQ: go on until told to stop.
        a.call_cq(true, "", 41 * P).unwrap();
        let (sent, ..) = run(&mut a, &mut b, 41, 80, &[]);
        assert_eq!(sent.len(), 40);
        a.stop();
        assert!(a.next(200 * P).0.is_empty());
    }

    #[test]
    fn stops_when_the_station_answers_someone_else() {
        let mut a = engine("K1ABC", "FN42");
        a.answer(0, &heard("CQ N0AA EN10", -5), 0).unwrap();
        assert!(a.heard(2, &[heard("CQ N0AA EN10", -5)], 0).is_empty());
        let events = a.heard(2, &[heard("W9XYZ N0AA -03", -5)], 0);
        assert_eq!(events, [Event::Stopped("N0AA answered W9XYZ".into())]);
        assert!(!a.enabled());
    }

    #[test]
    fn ignores_what_it_should() {
        let mut a = engine("K1ABC", "FN42");
        assert!(engine("", "").call_cq(true, "", 0).is_err());
        assert!(a.answer(0, &heard("K1ABC <...> 73", 0), 0).is_err());
        assert!(a.answer(0, &heard("CQ K1ABC FN42", 0), 0).is_err());
        a.call_cq(true, "", 0).unwrap();
        // Doubtful, not to us, leftovers from an earlier contact.
        a.heard(1, &[Heard { doubtful: true, ..heard("K1ABC W9XYZ EN37", 0) }], 0);
        a.heard(1, &[heard("N0AA W9XYZ EN37", 0), heard("K1ABC W9XYZ 73", 0), heard("K1ABC W9XYZ RR73", 0)], 0);
        assert_eq!(upcoming(&a), "CQ K1ABC FN42");
        // Two callers: the stronger is worked, the second does not disturb it.
        a.heard(3, &[heard("K1ABC W9XYZ EN37", -3), heard("K1ABC N0AA EN10", -5)], 0);
        assert_eq!(upcoming(&a), "W9XYZ K1ABC -03");
        assert!(a.answered(3) && !a.answered(5));
        // A stray RR73 before any report must not log.
        assert!(a.heard(5, &[heard("K1ABC W9XYZ RR73", 0)], 0).is_empty());
        // Nothing goes out after stopping, whatever arrives.
        a.stop();
        a.heard(5, &[heard("K1ABC W9XYZ R-10", 0)], 0);
        assert!(a.next(0).0.is_empty() && !a.is_our_period(4));
    }

    /// Give `a` what it hears in each odd period, and collect what it sends.
    fn play(a: &mut Engine, from: u64, heard_by_a: &[&[&str]]) -> (Vec<String>, Vec<Event>) {
        let (mut sent, mut events) = (Vec::new(), Vec::new());
        for (i, list) in heard_by_a.iter().enumerate() {
            let period = from + 2 * i as u64;
            let list: Vec<Heard> = list.iter().map(|m| heard(m, -7)).collect();
            // The decoder reports early passes first, then everything again.
            events.extend(a.heard(period, &list[..list.len() / 2], period * P));
            events.extend(a.heard(period, &list, period * P));
            let (list, e) = a.next((period + 1) * P);
            events.extend(e);
            if !list.is_empty() {
                events.extend(a.sent((period + 1) * P + 13_000));
                sent.push(list.into_iter().map(|s| s.text).collect::<Vec<_>>().join(" | "));
            }
        }
        (sent, events)
    }

    fn logged(events: &[Event]) -> Vec<&str> {
        events.iter().filter_map(|e| if let Event::Log(q) = e { Some(q.call.as_str()) } else { None }).collect()
    }

    #[test]
    fn works_all_callers_then_calls_cq_again() {
        let mut a = engine("K1ABC", "FN42");
        a.call_cq(true, "", 0).unwrap();
        let (sent, events) = play(&mut a, 1, &[
            &["K1ABC W9XYZ EN37", "K1ABC N0AA EN10"],
            &["K1ABC W9XYZ R-05", "K1ABC G4ABC IO91", "K1ABC N0AA EN10"], // another caller joins
            &["K1ABC W9XYZ 73"],
            &["K1ABC N0AA R-11"],
            &[], // no 73, which is normal
            &["K1ABC G4ABC R+02"],
            &["K1ABC G4ABC 73"],
            &[],
        ]);
        assert_eq!(sent, [
            "W9XYZ K1ABC -07", "W9XYZ K1ABC RR73", "N0AA K1ABC -07", "N0AA K1ABC RR73", "G4ABC K1ABC -07", "G4ABC K1ABC RR73",
            "CQ K1ABC FN42", "CQ K1ABC FN42"
        ]);
        assert_eq!(logged(&events), ["W9XYZ", "N0AA", "G4ABC"]);
        assert_eq!(events.len(), 3, "{events:?}");
        // Calling another station from the list, in our own periods, and back to CQ.
        a.answer(18, &heard("CQ VE3AA FN03", -9), 18 * P).unwrap();
        assert!(a.is_our_period(19) && a.status().cq_mode);
        assert_eq!(one(&mut a, 19 * P).0.unwrap(), "VE3AA K1ABC FN42");
        a.sent(19 * P);
        a.heard(20, &[heard("K1ABC VE3AA -01", 0)], 20 * P);
        assert_eq!(one(&mut a, 21 * P).0.unwrap(), "VE3AA K1ABC R+00");
        a.sent(21 * P);
        a.heard(22, &[heard("K1ABC VE3AA RR73", 0)], 22 * P);
        assert_eq!(one(&mut a, 23 * P).0.unwrap(), "VE3AA K1ABC 73");
        a.sent(23 * P);
        assert_eq!((upcoming(&a).as_str(), a.is_our_period(24)), ("CQ K1ABC FN42", true));
    }

    #[test]
    fn drops_callers_who_go_away() {
        let mut a = engine("K1ABC", "FN42");
        a.call_cq(true, "", 0).unwrap();
        // W9XYZ is never heard again; G4ABC works someone else meanwhile.
        let (sent, events) = play(&mut a, 1, &[
            &["K1ABC W9XYZ EN37", "K1ABC N0AA EN10", "K1ABC G4ABC IO91"],
            &["VE3AA G4ABC -10"],
            &[],
            &[],
            &["K1ABC N0AA R-11"],
            &["K1ABC N0AA 73"],
        ]);
        assert_eq!(sent, [
            "W9XYZ K1ABC -07", "W9XYZ K1ABC -07", "W9XYZ K1ABC -07", "N0AA K1ABC -07", "N0AA K1ABC RR73", "CQ K1ABC FN42"
        ]);
        assert_eq!(logged(&events), ["N0AA"]);
        assert!(events.contains(&Event::Note("No reply from W9XYZ".into())));
        // W9XYZ comes back with the rest of the contact.
        let (sent, events) = play(&mut a, 13, &[&["K1ABC W9XYZ R-05"], &["K1ABC W9XYZ 73"]]);
        assert_eq!(sent, ["W9XYZ K1ABC RR73", "CQ K1ABC FN42"]);
        assert_eq!(logged(&events), ["W9XYZ"]);
        // A caller who has been silent too long is not called.
        a.heard(17, &[heard("K1ABC VE3AA FN03", 0), heard("K1ABC W1AW FN31", 0)], 17 * P);
        assert_eq!(a.status().waiting, ["W1AW"]);
        a.stop();
        a.resume(60 * P).unwrap();
        a.contacts.clear();
        assert_eq!(one(&mut a, 60 * P).0.unwrap(), "CQ K1ABC FN42");
    }

    #[test]
    fn repeats_a_lost_rr73_but_logs_once() {
        let mut a = engine("K1ABC", "FN42");
        a.call_cq(true, "", 0).unwrap();
        let (sent, events) = play(&mut a, 1, &[
            &["K1ABC W9XYZ EN37"],
            &["K1ABC W9XYZ R-05"],
            &[],                    // not heard, so we go back to CQ
            &["K1ABC W9XYZ R-05"],  // but they are still waiting
            &[],
            &["K1ABC W9XYZ EN37"], // and even start again
            &["K1ABC W9XYZ R-05"],
            &["K1ABC W9XYZ 73"],
        ]);
        assert_eq!(sent, [
            "W9XYZ K1ABC -07", "W9XYZ K1ABC RR73", "CQ K1ABC FN42", "W9XYZ K1ABC RR73", "CQ K1ABC FN42", "W9XYZ K1ABC -07",
            "W9XYZ K1ABC RR73", "CQ K1ABC FN42"
        ]);
        assert_eq!(logged(&events), ["W9XYZ"]);
    }

    /// An engine that works three at once.
    fn three() -> Engine {
        let mut a = engine("K1ABC", "FN42");
        a.set_signals(3, 1500, 2900);
        a
    }

    #[test]
    fn works_several_callers_together() {
        let mut a = three();
        a.call_cq(true, "", 0).unwrap();
        let (sent, events) = play(&mut a, 1, &[
            &["K1ABC W9XYZ EN37", "K1ABC N0AA EN10", "K1ABC G4ABC IO91", "K1ABC VE3AA FN03"],
            // N0AA is slow; the others go on without it.
            &["K1ABC W9XYZ R-05", "K1ABC G4ABC R+01", "K1ABC VE3AA FN03"],
            &["K1ABC W9XYZ 73", "K1ABC N0AA R-11"], // VE3AA takes the first free place
            &["K1ABC VE3AA R-02"],
            &["K1ABC VE3AA 73"],
            &[],
        ]);
        assert_eq!(sent, [
            "W9XYZ K1ABC -07 | N0AA K1ABC -07 | G4ABC K1ABC -07",
            "W9XYZ K1ABC RR73 | N0AA K1ABC -07 | G4ABC K1ABC RR73",
            "N0AA K1ABC RR73 | VE3AA K1ABC -07",
            "VE3AA K1ABC RR73",
            "CQ K1ABC FN42",
            "CQ K1ABC FN42",
        ]);
        assert_eq!(logged(&events), ["W9XYZ", "G4ABC", "N0AA", "VE3AA"]);
    }

    #[test]
    fn answers_where_called_without_overlap() {
        let mut a = three();
        a.call_cq(true, "", 0).unwrap();
        let at = |m: &str, freq_hz| Heard { freq_hz, ..heard(m, -7) };
        a.heard(1, &[at("K1ABC W9XYZ EN37", 700), at("K1ABC N0AA EN10", 710), at("K1ABC G4ABC IO91", 2990)], P);
        let (signals, _) = a.next(2 * P);
        assert_eq!(signals.iter().map(|s| s.freq_hz).collect::<Vec<_>>(), [700, 760, 2900]);
        // The frequency stays the same if they move, and is the one logged.
        a.sent(2 * P);
        a.heard(3, &[at("K1ABC W9XYZ R-05", 900)], 3 * P);
        assert_eq!(a.next(4 * P).0[0], Signal { text: "W9XYZ K1ABC RR73".into(), freq_hz: 700 });
        assert!(matches!(&a.sent(4 * P)[..], [Event::Log(q)] if q.tx_hz == 700));
    }

    #[test]
    fn works_selected_stations() {
        let mut a = three();
        let cq = |call: &str| heard(&format!("CQ {call} EN10"), -7);
        // G4ABC transmits in even periods, so it cannot be worked with the others.
        a.work(&[(1, cq("W9XYZ")), (1, cq("N0AA")), (2, cq("G4ABC"))], 2 * P).unwrap();
        assert!(!a.status().cq_mode);
        assert_eq!(a.status().waiting, ["G4ABC"]);
        let (sent, events) = play(&mut a, 3, &[
            &["K1ABC W9XYZ -01", "VE3AA N0AA -10"], // N0AA answers someone else
            &["K1ABC W9XYZ RR73", "VE3AA N0AA RR73"], // and is free again
            &["K1ABC N0AA -03"],
            &["K1ABC N0AA RR73"],
        ]);
        assert_eq!(sent, [
            "W9XYZ K1ABC R-07", "W9XYZ K1ABC 73 | N0AA K1ABC FN42", "N0AA K1ABC R-07", "N0AA K1ABC 73"
        ]);
        assert_eq!(logged(&events), ["W9XYZ", "N0AA"]);
        // Now the other periods.
        assert!(a.enabled() && a.next(12 * P).0.is_empty());
        assert_eq!(one(&mut a, 13 * P).0.unwrap(), "G4ABC K1ABC FN42");
        a.sent(13 * P);
        a.heard(14, &[heard("K1ABC G4ABC -03", 0)], 14 * P);
        assert_eq!(one(&mut a, 15 * P).0.unwrap(), "G4ABC K1ABC R+00");
        a.sent(15 * P);
        a.heard(16, &[heard("K1ABC G4ABC RR73", 0)], 16 * P);
        assert_eq!(one(&mut a, 17 * P).0.unwrap(), "G4ABC K1ABC 73");
        assert_eq!(a.sent(17 * P), [Event::Stopped("Contact complete".into())]);
        assert!(!a.enabled());
    }

    #[test]
    fn answered_by_a_station_that_sends_to_several() {
        let both = [heard("K1ABC N0AA -03", 0), heard("W9XYZ N0AA -10", 0)];
        for order in [[0, 1], [1, 0]] {
            let list = order.map(|i| both[i].clone());
            // A station we called.
            let mut a = engine("K1ABC", "FN42");
            a.answer(0, &heard("CQ N0AA EN10", -5), 0).unwrap();
            assert!(a.heard(2, &list, 0).is_empty());
            assert_eq!(upcoming(&a), "N0AA K1ABC R+00");
            // One that called us, also when its messages come in two passes.
            let mut a = engine("K1ABC", "FN42");
            a.call_cq(true, "", 0).unwrap();
            a.heard(1, &[heard("K1ABC G4ABC IO91", 0)], P);
            a.heard(3, &list, 3 * P);
            a.heard(3, &both[1..], 3 * P);
            assert_eq!(a.status().waiting, ["N0AA"]);
        }
    }

    #[test]
    fn calls_cq_pota() {
        let (mut a, mut b) = (engine("K1ABC", "FN42ab"), engine("W9XYZ", "EN37"));
        a.call_cq(true, "POTA", 0).unwrap();
        b.answer(0, &heard("CQ POTA K1ABC FN42", -5), 0).unwrap();
        let (sent, log_a, _) = run(&mut a, &mut b, 1, 8, &[]);
        assert_eq!((log_a.len(), sent.last().unwrap().as_str()), (1, "CQ POTA K1ABC FN42"));
        a.call_cq(true, "", 0).unwrap();
        assert_eq!(upcoming(&a), "CQ K1ABC FN42");
        assert!(engine("W1AW/5LA", "FN42").call_cq(true, "POTA", 0).is_err());
    }

    fn calls(e: &Engine) -> Vec<String> {
        e.status().contacts.into_iter().map(|c| c.call).collect()
    }

    /// CQs as heard, given as callsign and strength, each on its own frequency.
    fn cqs(list: &[(&str, i32)]) -> Vec<Heard> {
        let at = |(i, (call, snr)): (usize, &(&str, i32))| Heard { freq_hz: 500 + 200 * i as u32, ..heard(&format!("CQ {call} EN10"), *snr) };
        list.iter().enumerate().map(at).collect()
    }

    #[test]
    fn auto_answer_works_the_strongest_first() {
        let mut a = three();
        a.set_worked(Some(["W1OLD".to_string()].into()));
        a.set_auto(true, 0).unwrap();
        a.heard(0, &[], 0);
        // Two passes of the decoder, the second with more.
        let list = [("W9XYZ", -15), ("W1OLD", 20), ("N0AA", 3), ("G4ABC", -20), ("VE3AA", -2)];
        a.heard(1, &cqs(&list)[..2], 2 * P - 1000);
        assert!(calls(&a).is_empty(), "wait for the rest");
        let mut all = cqs(&list);
        all.push(Heard { doubtful: true, ..heard("CQ K9BAD EN10", 30) });
        all.push(heard("N0CALL W5BSY EM10", 30));
        a.heard(1, &all, 2 * P);
        assert!(a.is_our_period(2));
        let (signals, _) = a.next(2 * P);
        assert_eq!(calls(&a), ["N0AA", "VE3AA", "W9XYZ"]);
        assert_eq!(signals.iter().map(|s| s.freq_hz).collect::<Vec<_>>(), [900, 1300, 500], "where they call");
        a.sent(2 * P + 13_000);
        // N0AA answers someone else, which makes room for the last.
        let mut next = vec![heard("K5XX N0AA -03", 3)];
        next.extend(cqs(&[("G4ABC", -20), ("W1OLD", 20)]));
        a.heard(3, &next, 4 * P);
        a.next(4 * P);
        assert_eq!(calls(&a), ["VE3AA", "W9XYZ", "G4ABC"]);
        // Later N0AA is free again.
        a.sent(4 * P + 13_000);
        a.drop_station("G4ABC");
        a.heard(5, &cqs(&[("N0AA", 3), ("G4ABC", 9)]), 6 * P);
        a.next(6 * P);
        assert_eq!(calls(&a), ["VE3AA", "W9XYZ", "N0AA"]);
    }

    #[test]
    fn auto_answer_skips_directed_calls() {
        let mut a = three();
        a.set_signals(5, 1500, 2900);
        a.set_auto(true, 0).unwrap();
        a.heard(10, &[], 11 * P);
        let list = ["CQ DX N0AA EN10", "CQ EU W9XYZ EN37", "CQ NE W7DEL CN88", "CQ 290 K5XX EM10", "CQ TEST K9BB EN50",
            "CQ POTA G4ABC IO91", "CQ SOTA W1AA FN42", "CQ VE3AA FN03"];
        let list: Vec<_> = list.iter().enumerate().map(|(i, m)| Heard { freq_hz: 400 + 200 * i as u32, ..heard(m, -(i as i32)) }).collect();
        a.heard(11, &list, 12 * P);
        let mut with_pota = a.clone();
        with_pota.set_pota(true, 0).unwrap();
        with_pota.next(12 * P);
        assert_eq!(calls(&with_pota), ["G4ABC", "W1AA", "VE3AA"]);
        a.next(12 * P);
        assert_eq!(calls(&a), ["W1AA", "VE3AA"], "POTA has its own switch");
        // The operator can still choose one.
        a.work(&[(11, list[0].clone())], 12 * P).unwrap();
        assert_eq!(calls(&a).last().unwrap(), "N0AA");
    }

    #[test]
    fn auto_answer_goes_on_until_switched_off() {
        let (mut a, mut b) = (engine("K1ABC", "FN42"), engine("W9XYZ", "EN37"));
        b.call_cq(true, "", 0).unwrap();
        a.set_auto(true, 0).unwrap();
        let (sent, log_a, log_b) = run(&mut a, &mut b, 0, 7, &[]);
        assert_eq!((log_a.len(), log_b.len()), (1, 1), "{sent:?}");
        assert!(a.enabled() && a.status().auto && a.status().contacts.is_empty());
        // Not again, once it is in the log.
        a.set_worked(Some(["W9XYZ".to_string()].into()));
        let (sent, ..) = run(&mut a, &mut b, 7, 40, &[]);
        assert!(sent.iter().all(|m| m == "CQ W9XYZ EN37"), "{sent:?}");
        assert_eq!(a.set_auto(false, 50 * P).unwrap(), [Event::Stopped("Auto answer is off".into())]);
        assert!(!a.enabled());
        // Stop, or a new band, switches it off at once.
        a.set_auto(true, 50 * P).unwrap();
        a.stop();
        assert!(!a.status().auto);
        a.set_auto(true, 50 * P).unwrap();
        a.clear();
        a.heard(51, &cqs(&[("N0AA", 0)]), 52 * P);
        assert!(!a.status().auto && a.next(52 * P).0.is_empty());
        // Switching it off lets a contact in progress finish.
        a.set_auto(true, 52 * P).unwrap();
        a.heard(52, &[], 53 * P);
        a.heard(53, &cqs(&[("N0AA", 0)]), 54 * P);
        assert_eq!(a.next(54 * P).0.len(), 1);
        assert!(a.set_auto(false, 54 * P).unwrap().is_empty() && a.enabled());
    }

    #[test]
    fn auto_answer_leaves_silent_stations_alone_for_a_while() {
        let mut a = engine("K1ABC", "FN42");
        a.set_auto(true, 0).unwrap();
        let mut called = Vec::new();
        for n in 0..50 {
            let now = n * P;
            if a.is_our_period(n) {
                let (signals, _) = a.next(now);
                if let Some(s) = signals.first() {
                    called.push((n, s.text.split(' ').next().unwrap().to_string()));
                    a.sent(now + 13_000);
                    continue;
                }
            }
            // They call in even periods, and never hear us.
            a.heard(n, &if n % 2 == 0 { cqs(&[("N0AA", 5), ("W9XYZ", -5)]) } else { vec![] }, now + P);
        }
        let of = |call: &str| called.iter().filter(|c| c.1 == call).map(|c| c.0).collect::<Vec<_>>();
        let (strong, weak) = (of("N0AA"), of("W9XYZ"));
        assert_eq!(strong[..3], [1, 3, 5], "{called:?}");
        assert_eq!(weak[0], 7, "{called:?}");
        assert!(strong.len() > 3 && (strong[3] - 7) * P >= TRY_AGAIN_MS - 2 * P, "{called:?}");
        assert!(a.enabled());
    }

    #[test]
    fn auto_answer_compares_both_periods() {
        let mut a = three();
        a.set_auto(true, 0).unwrap();
        let (even, odd) = (cqs(&[("N0AA", -18)]), cqs(&[("W9XYZ", 8)]));
        // Hold on for the stronger one, which was heard a period earlier.
        a.heard(11, &odd, 12 * P);
        assert!(a.next(12 * P).0.is_empty(), "nothing known of the even periods");
        a.heard(12, &even, 13 * P);
        assert!(a.next(13 * P).0.is_empty());
        a.heard(13, &odd, 14 * P);
        assert_eq!(a.next(14 * P).0[0].text, "W9XYZ K1ABC FN42");
        a.sent(14 * P + 13_000);
        assert!(!a.is_our_period(15), "only after every contact has ended");
    }

    #[test]
    fn auto_answer_works_those_who_call_us() {
        let sent = |a: &mut Engine, n: u64| a.next(n * P).0.into_iter().map(|s| s.text).collect::<Vec<_>>();
        let mut a = three();
        a.set_auto(true, 0).unwrap();
        // Nobody calls CQ. Two stations call us, one doubtfully.
        a.heard(10, &[], 11 * P);
        a.heard(11, &[heard("K1ABC W9XYZ EN37", -12), Heard { doubtful: true, ..heard("K1ABC N0AA EN10", 0) }], 12 * P);
        assert_eq!(sent(&mut a, 12), ["W9XYZ K1ABC -12"]);
        a.sent(12 * P + 13_000);
        a.heard(13, &[heard("K1ABC W9XYZ R-05", -12)], 14 * P);
        assert_eq!(sent(&mut a, 14), ["W9XYZ K1ABC RR73"]);
        assert!(matches!(&a.sent(14 * P + 13_000)[..], [Event::Log(f)] if f.call == "W9XYZ"));
        assert!(a.enabled());

        // Callers take the places of stations that have not replied to us.
        let mut a = three();
        a.set_auto(true, 0).unwrap();
        a.heard(10, &[], 11 * P);
        a.heard(11, &cqs(&[("VE3AA", 9), ("G4ABC", 5), ("N0AA", 1)]), 12 * P);
        assert_eq!(sent(&mut a, 12).len(), 3);
        a.sent(12 * P + 13_000);
        let list = [heard("K1ABC G4ABC -08", 5), heard("K1ABC W9XYZ EN37", -20), heard("K1ABC W1AW FN31", -3)];
        a.heard(13, &list[1..], 14 * P - 1000);
        a.heard(13, &list, 14 * P); // the last pass brings G4ABC's reply
        let mut calls_now = sent(&mut a, 14);
        calls_now.sort();
        assert_eq!(calls_now, ["G4ABC K1ABC R+05", "W1AW K1ABC -03", "W9XYZ K1ABC -20"]);

        // One in the other periods: call no more CQ stations here first.
        let mut a = three();
        a.set_auto(true, 0).unwrap();
        a.heard(10, &[heard("K1ABC W9XYZ EN37", -12)], 10 * P + 14_000);
        assert_eq!(sent(&mut a, 11), ["W9XYZ K1ABC -12"]);

        // With auto answer off, a stranger's call starts nothing.
        let mut a = three();
        a.work(&[(11, heard("CQ N0AA EN10", 0))], 12 * P).unwrap();
        a.heard(13, &[heard("K1ABC W9XYZ EN37", -12)], 14 * P);
        assert_eq!(calls(&a), ["N0AA"]);
    }

    /// Strong stations in the even periods must not keep us from the odd ones.
    #[test]
    fn auto_answer_takes_turns_between_periods() {
        let mut a = three();
        a.set_signals(1, 1500, 2900);
        a.set_auto(true, 0).unwrap();
        let mut sides = Vec::new();
        for n in 10..130 {
            let (signals, _) = if a.is_our_period(n) { a.next(n * P) } else { Default::default() };
            if !signals.is_empty() {
                if sides.last() != Some(&(n % 2)) {
                    sides.push(n % 2);
                }
                a.sent(n * P + 13_000);
                continue;
            }
            // New stations keep coming on both sides, and none replies.
            let call = format!("W{}A{}", n / 2 % 10, char::from(b'A' + (n / 20) as u8));
            a.heard(n, &cqs(&[(&call, if n % 2 == 0 { 10 } else { -10 })]), (n + 1) * P - 100);
        }
        assert!(sides.len() >= 4, "{sides:?}");
        // With nobody on the other side, it stays and does not wait for them.
        let mut a = three();
        a.set_signals(1, 1500, 2900);
        a.set_auto(true, 0).unwrap();
        let (mut quiet, mut longest) = (0, 0);
        for n in 10..130 {
            let (signals, _) = if a.is_our_period(n) { a.next(n * P) } else { Default::default() };
            if !signals.is_empty() {
                assert_eq!(n % 2, 1);
                a.sent(n * P + 13_000);
                quiet = 0;
                continue;
            }
            quiet += 1;
            longest = longest.max(quiet);
            let call = format!("W{}A{}", n / 2 % 10, char::from(b'A' + (n / 20) as u8));
            a.heard(n, &if n % 2 == 0 { cqs(&[(&call, 0)]) } else { Vec::new() }, (n + 1) * P - 100);
        }
        assert!(longest <= 4, "{longest} periods");
    }

    #[test]
    fn auto_answer_with_cq() {
        let mut a = three();
        a.call_cq(true, "", 0).unwrap();
        a.set_auto(true, 0).unwrap();
        assert_eq!(a.next(0).0[0].text, "CQ K1ABC FN42");
        a.sent(13_000);
        let mut list = cqs(&[("N0AA", 5), ("VE3AA", 6), ("G4ABC", 7)]);
        list.push(Heard { freq_hz: 2000, ..heard("K1ABC W9XYZ EN37", -20) });
        a.heard(1, &list, 2 * P);
        a.next(2 * P);
        assert_eq!(calls(&a), ["W9XYZ", "G4ABC", "VE3AA"], "those who call us come first");
    }

    #[test]
    fn works_the_strongest_callers_first() {
        let mut a = engine("K1ABC", "FN42");
        a.set_signals(1, 1500, 2900);
        a.call_cq(true, "", 0).unwrap();
        a.next(0);
        a.sent(13_000);
        a.heard(1, &[heard("K1ABC W9XYZ EN37", -15), heard("K1ABC N0AA EN10", 3), heard("K1ABC G4ABC IO91", -7)], 2 * P);
        assert_eq!(calls(&a), ["N0AA"]);
        assert_eq!(a.status().waiting, ["G4ABC", "W9XYZ"]);
        // A stronger one later goes ahead of those waiting, not of the one in progress.
        a.next(2 * P);
        a.sent(2 * P + 13_000);
        a.heard(3, &[heard("K1ABC VE3AA FN03", 9)], 4 * P);
        assert_eq!((calls(&a), a.status().waiting), (vec!["N0AA".to_string()], ["VE3AA", "G4ABC", "W9XYZ"].map(String::from).to_vec()));
    }

    /// With nothing else on, it finds them in either period, and only them.
    #[test]
    fn works_pota_stations_by_itself() {
        let pota = |call: &str| [heard(&format!("CQ POTA {call} EN10"), -9)];
        for side in [0, 1] {
            let mut a = three();
            a.set_pota(true, 0).unwrap();
            assert!(a.enabled() && a.status().pota && !a.status().auto);
            // Plain CQs are left alone.
            let others = [heard("CQ VE3AA EN10", 5)];
            for n in 10..14 {
                a.heard(n, &others, (n + 1) * P);
                assert!(a.next((n + 1) * P).0.is_empty());
            }
            // One side hears nothing at all.
            let (mut n, mut sent) = (14, Vec::new());
            while sent.is_empty() {
                let list = if n % 2 == side { pota("N0AA").to_vec() } else { Vec::new() };
                a.heard(n, &list, (n + 1) * P);
                n += 1;
                sent = a.next(n * P).0;
                assert!(n < 18, "side {side}");
            }
            assert_eq!((sent[0].text.as_str(), n % 2), ("N0AA K1ABC FN42", 1 - side));
            a.sent(n * P + 13_000);
            a.heard(n + 1, &[heard("K1ABC N0AA R-05", -9)], (n + 2) * P);
            a.next((n + 2) * P);
            a.sent((n + 2) * P + 13_000);
            a.next((n + 4) * P);
            assert!(a.enabled() && a.status().contacts.is_empty(), "goes on listening");
            assert_eq!(a.set_pota(false, (n + 5) * P).unwrap(), [Event::Stopped("Auto work POTA is off".into())]);
            assert!(!a.enabled());
        }
        // Stopping switches it off, and so does changing band.
        for change_band in [false, true] {
            let mut a = three();
            a.set_pota(true, 0).unwrap();
            if change_band { a.clear() } else { a.stop() }
            assert!(!a.enabled() && !a.status().pota);
        }
        // Each of the two goes on without the other.
        let mut a = three();
        a.set_auto(true, 0).unwrap();
        a.set_pota(true, 0).unwrap();
        assert!(a.set_auto(false, 0).unwrap().is_empty() && a.enabled());
        a.set_auto(true, 0).unwrap();
        assert!(a.set_pota(false, 0).unwrap().is_empty() && a.enabled());
    }

    #[test]
    fn waits_for_a_busy_pota_station() {
        let sent = |a: &mut Engine, n: u64| {
            let list: Vec<String> = a.next(n * P).0.into_iter().map(|s| s.text).collect();
            a.sent(n * P + 13_000);
            list
        };
        let start = || {
            let mut a = three();
            a.set_pota(true, 0).unwrap();
            a.heard(10, &[], 11 * P);
            a.heard(11, &[heard("CQ POTA W8AA EN82", -5)], 12 * P);
            assert_eq!(sent(&mut a, 12), ["W8AA K1ABC FN42"]);
            a
        };
        // It answers someone else, twice, without calling CQ in between.
        let mut a = start();
        let busy = [heard("N0AA W8AA -10", -5)];
        assert_eq!(a.heard(13, &busy, 14 * P - 1000), [Event::Note("W8AA answered N0AA; waiting for them to finish".into())]);
        assert!(a.heard(13, &busy, 14 * P).is_empty(), "the last pass repeats it");
        assert!(sent(&mut a, 14).is_empty());
        assert_eq!(a.status().waiting, ["W8AA"]);
        a.heard(15, &[heard("N0AA W8AA RR73", -5)], 16 * P);
        assert_eq!(sent(&mut a, 16), ["W8AA K1ABC FN42"]);
        a.heard(17, &[heard("VE3AA W8AA -12", -5)], 18 * P);
        assert!(sent(&mut a, 18).is_empty());
        a.heard(19, &[heard("VE3AA W8AA RR73", -5)], 20 * P);
        assert_eq!(sent(&mut a, 20), ["W8AA K1ABC FN42"]);
        // We missed that it was busy, and hear only the end.
        a.heard(21, &[heard("G4ABC W8AA 73", -5)], 22 * P);
        assert_eq!(sent(&mut a, 22), ["W8AA K1ABC FN42"]);
        a.heard(23, &[heard("K1ABC W8AA -08", -5)], 24 * P);
        assert_eq!(sent(&mut a, 24), ["W8AA K1ABC R-05"]);

        // While it is busy, someone calls us, and is worked.
        let mut a = start();
        a.heard(13, &[busy[0].clone(), heard("K1ABC KO6AA DM13", -15)], 14 * P);
        assert_eq!(sent(&mut a, 14), ["KO6AA K1ABC -15"]);
        a.heard(15, &[heard("N0AA W8AA RR73", -5), heard("K1ABC KO6AA R-09", -15)], 16 * P);
        let mut both = sent(&mut a, 16);
        both.sort();
        assert_eq!(both, ["KO6AA K1ABC RR73", "W8AA K1ABC FN42"]);

        // With everyone busy, switching it off ends it.
        let mut a = start();
        a.heard(13, &busy, 14 * P);
        assert_eq!(a.set_pota(false, 14 * P).unwrap(), [Event::Stopped("Auto work POTA is off".into())]);
        assert!(!a.enabled());
    }

    #[test]
    fn cq_mode_calls_pota_stations() {
        let pota = |call: &str, snr_db: i32, freq_hz: u32| Heard { freq_hz, ..heard(&format!("CQ POTA {call} EN10"), snr_db) };
        let mut a = three();
        a.set_pota(true, 0).unwrap();
        a.set_worked(Some(["W1OLD".to_string()].into()));
        a.call_cq(true, "", 0).unwrap();
        a.next(0);
        a.sent(13_000);
        let mut list = cqs(&[("VE3AA", 9)]);
        list.extend([pota("N0AA", -9, 800), pota("G4ABC", -3, 1900), pota("W1OLD", 12, 2400), heard("CQ DX K9ZZ EN10", 8)]);
        list.push(Heard { freq_hz: 1400, ..heard("K1ABC W9XYZ EN37", -20) });
        a.heard(1, &list, 2 * P);
        let sent: Vec<String> = a.next(2 * P).0.into_iter().map(|s| s.text).collect();
        assert_eq!(sent, ["W9XYZ K1ABC -20", "G4ABC K1ABC FN42", "N0AA K1ABC FN42"], "not plain CQ, CQ DX or worked stations");
        a.sent(2 * P + 13_000);

        // None of them replies: back to CQ, and not to the same stations at once.
        let mut n = 4;
        while !a.status().contacts.is_empty() {
            a.heard(n - 1, &list[..3], n * P);
            a.next(n * P);
            a.sent(n * P + 13_000);
            n += 2;
            assert!(n < 20, "{:?}", a.status());
        }
        a.heard(n - 1, &list[..3], n * P);
        assert_eq!(a.next(n * P).0[0].text, "CQ K1ABC FN42");

        // Nor are they called with this off, in either mode.
        for auto in [false, true] {
            let mut a = three();
            a.call_cq(true, "", 0).unwrap();
            a.set_auto(auto, 0).unwrap();
            a.heard(1, &list[1..3], 2 * P);
            assert_eq!(a.next(2 * P).0[0].text, "CQ K1ABC FN42");
        }

        // Nobody is called if the log cannot tell who was worked.
        let mut a = three();
        a.set_pota(true, 0).unwrap();
        a.set_worked(None);
        a.call_cq(true, "", 0).unwrap();
        a.heard(1, &list[..3], 2 * P);
        assert_eq!(a.next(2 * P).0[0].text, "CQ K1ABC FN42");
    }

    #[test]
    fn stations_can_be_added_one_at_a_time() {
        let mut a = three();
        let cq = |call: &str| (1, heard(&format!("CQ {call} EN10"), -7));
        a.work(&[cq("W9XYZ")], P).unwrap();
        a.next(2 * P);
        // These are added while we are transmitting to the first.
        for call in ["N0AA", "G4ABC", "VE3AA", "N0AA"] {
            a.work(&[cq(call)], 2 * P + 5_000).unwrap();
        }
        a.sent(2 * P + 13_000);
        let calls: Vec<String> = a.status().contacts.iter().map(|c| c.call.clone()).collect();
        assert_eq!(calls, ["W9XYZ", "N0AA", "G4ABC"]);
        assert_eq!(a.status().waiting, ["VE3AA"]);
        assert_eq!(a.status().contacts[0].tries, 1);
        assert_eq!(a.status().contacts[1].tries, 0, "not sent yet");
        assert_eq!(a.next(4 * P).0.len(), 3);
    }

    #[test]
    fn selected_stations_end() {
        // Stations that never answer, and one that is never free.
        let mut a = three();
        let cq = |call: &str| heard(&format!("CQ {call} EN10"), -7);
        a.work(&[(1, cq("W9XYZ")), (1, cq("N0AA")), (1, heard("W1AW G4ABC -10", 0))], P).unwrap();
        let mut sent = 0;
        for n in 1..60 {
            sent += a.next(2 * n * P).0.len();
            a.sent(2 * n * P);
        }
        assert_eq!(sent, 12);
        assert!(!a.enabled());
        // The operator can drop one, and it stays dropped.
        a.work(&[(121, cq("W9XYZ")), (121, cq("N0AA"))], 121 * P).unwrap();
        assert!(a.drop_station("N0AA").is_empty());
        a.heard(123, &[heard("K1ABC N0AA -03", 0)], 123 * P);
        assert_eq!(a.status().contacts.len(), 1);
        assert_eq!(a.drop_station("W9XYZ"), [Event::Stopped("No stations left".into())]);
    }

    #[test]
    fn a_late_decode_does_not_skip_a_message() {
        let mut a = three();
        a.call_cq(true, "", 0).unwrap();
        a.heard(1, &[heard("K1ABC W9XYZ EN37", 0)], P);
        a.next(2 * P);
        a.sent(2 * P);
        // Their answer is decoded only after we have begun repeating the report.
        assert_eq!(one(&mut a, 4 * P).0.unwrap(), "W9XYZ K1ABC +00");
        a.heard(3, &[heard("K1ABC W9XYZ R-05", 0)], 4 * P + 900);
        assert!(a.sent(4 * P + 13_000).is_empty(), "logged before RR73 was sent");
        assert_eq!(one(&mut a, 6 * P).0.unwrap(), "W9XYZ K1ABC RR73");
        assert_eq!(logged(&a.sent(6 * P)), ["W9XYZ"]);
    }

    #[test]
    fn logs_by_hand_only_once() {
        let mut a = engine("K1ABC", "FN42");
        assert!(a.log_now("W9XYZ", 0).is_none());
        a.answer(0, &heard("CQ W9XYZ EN37", -5), 0).unwrap();
        assert_eq!(a.log_now("W9XYZ", 5).unwrap().call, "W9XYZ");
        assert!(a.log_now("W9XYZ", 6).is_none());
    }

    #[test]
    fn knows_standard_callsigns() {
        for c in ["K1ABC", "W9XYZ/P", "9Z4A", "VE3AA", "W1AW", "KD4UWU", "3DA0A"] {
            assert_eq!(is_standard(c), c != "3DA0A", "{c}");
        }
        for c in ["W1AW/5LA", "VP2E/K1ABC", "HC1MD/2", "YS1GMVX", "K1ABC/QRP"] {
            assert!(!is_standard(c), "{c}");
        }
    }
}
