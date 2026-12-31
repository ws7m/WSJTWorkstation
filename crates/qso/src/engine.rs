//! Works one contact at a time, the way WSJT-X's automatic sequencing does.
//! After calling CQ it goes on: callers wait in a queue, and are worked in turn
//! until none are left, then it calls CQ again until the operator stops it.

use crate::message::{Parsed, Payload, base_call, parse};

/// Stop after sending the same message this many times without progress.
const MAX_TRIES: u32 = 6;
/// The same, while other callers are waiting.
const MAX_TRIES_BUSY: u32 = 3;
/// Forget a waiting caller who has not been heard calling us for this long.
const QUEUE_MS: u64 = 3 * 60_000;
/// Stop after this long without progress or operator action, except in CQ mode.
const WATCHDOG_MS: u64 = 6 * 60_000;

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
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Log(Finished),
    /// Transmitting has been switched off, and why.
    Stopped(String),
    /// Something the operator should know; transmitting goes on.
    Note(String),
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
    freq_hz: u32,
    step: Step,
    /// False when we are waiting to see if our RR73 was received.
    due: bool,
    /// The report, once we have sent it. Later messages repeat the same value.
    sent: Option<i32>,
    received: Option<i32>,
    start_ms: u64,
    logged: bool,
}

/// A caller to be worked later.
#[derive(Clone, Debug)]
struct Waiting {
    contact: Contact,
    parity: u64,
    heard_ms: u64,
}

/// What to show the operator.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub enabled: bool,
    /// Station being worked; empty when calling CQ or idle.
    pub call: String,
    pub grid: String,
    /// The message that will be sent next.
    pub next: String,
    /// We transmit in periods 0, 2, 4... of the minute, not 1, 3, 5...
    pub first: bool,
    pub freq_hz: u32,
    /// Goes back to calling CQ after each contact.
    pub cq_mode: bool,
    /// Callers waiting to be worked, in order.
    pub waiting: Vec<String>,
}

/// Decides what to send in each of our periods.
#[derive(Clone, Debug, Default)]
pub struct Engine {
    my_call: String,
    my_grid: String,
    period_ms: u64,
    enabled: bool,
    cq_mode: bool,
    /// The parity to call CQ in.
    cq_parity: u64,
    queue: Vec<Waiting>,
    /// Earlier contacts on this band, in case a station missed our last
    /// message, and so that none is logged twice.
    past: Vec<Contact>,
    contact: Option<Contact>,
    /// We transmit in periods whose number leaves this remainder modulo 2.
    parity: u64,
    tries: u32,
    active_ms: u64,
    /// Latest period in which the station we are working answered us.
    answered: Option<u64>,
}

impl Contact {
    fn new(call: &str, h: &Heard, step: Step, now_ms: u64) -> Contact {
        Contact {
            call: call.into(),
            grid: String::new(),
            snr_db: h.snr_db,
            freq_hz: h.freq_hz,
            step,
            due: true,
            sent: None,
            received: None,
            start_ms: now_ms,
            logged: false,
        }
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

impl Engine {
    pub fn new(period_ms: u64) -> Engine {
        Engine { period_ms, ..Default::default() }
    }

    /// Set who we are and the length of a period. Stops if anything changed.
    pub fn configure(&mut self, my_call: &str, my_grid: &str, period_ms: u64) {
        let my_grid = my_grid.get(..4).unwrap_or("");
        if (self.my_call.as_str(), self.my_grid.as_str(), self.period_ms) != (my_call, my_grid, period_ms) {
            *self = Engine { my_call: my_call.into(), my_grid: my_grid.into(), ..Engine::new(period_ms) };
        }
    }

    pub fn status(&self) -> Status {
        Status {
            enabled: self.enabled,
            call: self.contact.as_ref().map_or(String::new(), |c| c.call.clone()),
            grid: self.contact.as_ref().map_or(String::new(), |c| c.grid.clone()),
            next: self.message(),
            first: self.parity == 0,
            freq_hz: self.contact.as_ref().map_or(0, |c| c.freq_hz),
            cq_mode: self.cq_mode,
            waiting: self.queue.iter().map(|w| w.contact.call.clone()).collect(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// How far the contact has got, 0 to 5, as WSJT-X's decoder counts it.
    pub fn progress(&self) -> u8 {
        self.contact.as_ref().map_or(0, |c| c.step as u8 + 1)
    }

    /// Call CQ in even or odd periods and work everyone who answers, until
    /// the operator stops it.
    pub fn call_cq(&mut self, first: bool, now_ms: u64) -> Result<(), String> {
        self.check_ready()?;
        self.contact = None;
        self.queue.clear();
        self.cq_mode = true;
        self.cq_parity = u64::from(!first);
        self.parity = self.cq_parity;
        self.enable(now_ms);
        Ok(())
    }

    /// Reply to a message the operator chose, heard in the given period.
    pub fn answer(&mut self, period: u64, heard: &Heard, now_ms: u64) -> Result<(), String> {
        self.check_ready()?;
        let p = parse(&heard.message);
        if p.from.is_empty() {
            return Err("That message does not show who sent it".into());
        }
        if base_call(&p.from) == base_call(&self.my_call) {
            return Err("That is your own callsign".into());
        }
        if !is_standard(&p.from) && !is_standard(&self.my_call) {
            return Err("FT8 cannot carry two special callsigns in one contact".into());
        }
        // Choosing the station we are already working continues that contact.
        if self.contact.as_ref().is_none_or(|c| c.call != p.from) {
            self.retire();
            self.contact = Some(Contact::new(&p.from, heard, Step::Call, now_ms));
        }
        self.queue.retain(|w| w.contact.call != p.from);
        // Go back to CQ afterward only if that is what we were doing.
        self.cq_mode &= self.enabled;
        self.parity = (period + 1) % 2;
        self.enable(now_ms);
        if self.is_me(&p.to) {
            self.advance(p.payload, heard, &p.grid, now_ms);
        } else if let Some(c) = self.contact.as_mut().filter(|_| !p.grid.is_empty()) {
            c.grid = p.grid;
        }
        Ok(())
    }

    /// Switch transmitting on again for the current contact, or CQ.
    pub fn resume(&mut self, now_ms: u64) -> Result<(), String> {
        self.check_ready()?;
        if self.contact.is_none() && !self.cq_mode {
            return Err("Double-click a station, or call CQ".into());
        }
        if let Some(c) = &mut self.contact {
            c.due = true;
        }
        self.enable(now_ms);
        Ok(())
    }

    /// Stop transmitting, keeping the contact so it can be resumed or logged.
    pub fn stop(&mut self) {
        self.enabled = false;
    }

    /// Stop and forget the contact, for example after changing band.
    pub fn clear(&mut self) {
        self.stop();
        self.contact = None;
        self.cq_mode = false;
        self.queue.clear();
        self.past.clear();
    }

    /// Log the current contact now, complete or not.
    pub fn log_now(&mut self, now_ms: u64) -> Option<Finished> {
        let c = self.contact.as_mut().filter(|c| !c.logged)?;
        c.logged = true;
        Some(finished(c, now_ms))
    }

    /// Take in the messages decoded from one period.
    pub fn heard(&mut self, period: u64, list: &[Heard], now_ms: u64) -> Vec<Event> {
        let mut events = Vec::new();
        // Messages from our own periods are not replies to us.
        if !self.enabled || period % 2 == self.parity {
            return events;
        }
        for h in list {
            let p = parse(&h.message);
            if p.from.is_empty() {
                continue;
            }
            let to_me = self.is_me(&p.to);
            match &self.contact {
                Some(c) if base_call(&c.call) == base_call(&p.from) => {
                    if to_me {
                        self.answered = Some(period);
                        events.extend(self.advance(p.payload, h, &p.grid, now_ms));
                    } else if !p.to.is_empty() && c.step == Step::Call && !h.doubtful {
                        // Calling would now interfere with their contact.
                        let why = format!("{} answered {}", c.call, p.to);
                        events.push(self.give_up(why, now_ms));
                    }
                }
                _ if self.cq_mode && !h.doubtful && !self.is_me(&p.from) => self.queue(&p, h, now_ms),
                _ => {}
            }
            if !self.enabled {
                return events;
            }
        }
        if self.contact.is_none() && self.start_next(now_ms) {
            self.answered = Some(period);
        }
        events
    }

    /// Someone other than the station we are working was heard, in CQ mode.
    fn queue(&mut self, p: &Parsed, h: &Heard, now_ms: u64) {
        let same = |c: &Contact| base_call(&c.call) == base_call(&p.from);
        if !self.is_me(&p.to) {
            self.queue.retain(|w| !same(&w.contact)); // they have moved on
            return;
        }
        if !is_standard(&p.from) && !is_standard(&self.my_call) {
            return;
        }
        let waiting = self.queue.iter().position(|w| same(&w.contact));
        let mut contact = if let Some(i) = waiting {
            self.queue[i].contact.clone()
        } else {
            let past = self.past.iter().find(|c| same(c));
            match (p.payload, past) {
                (Payload::Call | Payload::Report(_), _) => {
                    let mut c = Contact::new(&p.from, h, Step::Report, now_ms);
                    c.logged = past.is_some_and(|p| p.logged);
                    c
                }
                // They missed our last message, or we gave up too soon.
                (Payload::RogerReport(_) | Payload::Rrr | Payload::Rr73, Some(c)) => c.clone(),
                _ => return,
            }
        };
        let Some(step) = contact.reply_to(p.payload) else { return };
        contact.step = step;
        contact.hear(h, &p.grid);
        // They transmit in the periods we are not using now.
        let new = Waiting { contact, parity: self.parity, heard_ms: now_ms };
        match waiting {
            Some(i) => self.queue[i] = new,
            None => self.queue.push(new),
        }
    }

    /// Begin with the next waiting caller. If there is none, return to CQ.
    fn start_next(&mut self, now_ms: u64) -> bool {
        self.tries = 0;
        self.active_ms = now_ms;
        self.queue.retain(|w| now_ms.saturating_sub(w.heard_ms) <= QUEUE_MS);
        if self.queue.is_empty() {
            self.parity = self.cq_parity;
            return false;
        }
        let mut w = self.queue.remove(0);
        if w.contact.sent.is_none() {
            w.contact.start_ms = now_ms;
        }
        self.parity = w.parity;
        self.contact = Some(w.contact);
        true
    }

    /// Put the current contact away, in case that station calls again.
    fn retire(&mut self) {
        if let Some(c) = self.contact.take().filter(|c| c.sent.is_some() || c.logged) {
            self.past.retain(|p| p.call != c.call);
            self.past.push(c);
        }
    }

    /// The current contact is not working out.
    fn give_up(&mut self, why: String, now_ms: u64) -> Event {
        if self.cq_mode {
            self.retire();
            self.answered = None;
            self.start_next(now_ms);
            Event::Note(why)
        } else {
            self.stop();
            Event::Stopped(why)
        }
    }

    /// Whether we already know what to send after this period, so there is no
    /// need to wait for the decoder's last pass.
    pub fn answered(&self, period: u64) -> bool {
        self.answered == Some(period)
    }

    pub fn is_our_period(&self, period: u64) -> bool {
        self.enabled && period % 2 == self.parity
    }

    /// The message to send now, or None. Call once at the start of each of our
    /// periods, then call [`Engine::sent`] after it has been transmitted.
    pub fn next(&mut self, now_ms: u64) -> (Option<String>, Vec<Event>) {
        if !self.enabled {
            return (None, Vec::new());
        }
        let mut events = Vec::new();
        if self.contact.as_ref().is_some_and(|c| !c.due) {
            // Nobody asked for our RR73 again, so the contact is complete.
            events.extend(self.finish(now_ms));
        }
        let limit = if self.queue.is_empty() { MAX_TRIES } else { MAX_TRIES_BUSY };
        if let Some(c) = self.contact.as_ref().filter(|_| self.tries >= limit) {
            let why = format!("No reply from {}", c.call);
            events.push(self.give_up(why, now_ms));
        } else if self.enabled && !self.cq_mode && now_ms.saturating_sub(self.active_ms) > WATCHDOG_MS {
            self.stop();
            events.push(Event::Stopped(format!("Stopped after {} minutes without a reply", WATCHDOG_MS / 60_000)));
        }
        if self.enabled && self.contact.is_none() {
            self.start_next(now_ms);
        }
        // The next station may need us in the other periods.
        let ours = self.is_our_period(now_ms / self.period_ms);
        (ours.then(|| self.message()), events)
    }

    /// The message from [`Engine::next`] was transmitted.
    pub fn sent(&mut self, now_ms: u64) -> Vec<Event> {
        self.tries += 1;
        let Some(c) = &mut self.contact else { return Vec::new() };
        let mut events = Vec::new();
        match c.step {
            Step::Report | Step::RogerReport => c.sent = Some(report_value(c)),
            Step::Rr73 => {
                c.due = false;
                events.extend(log(c, now_ms));
            }
            Step::Bye => events.extend(self.finish(now_ms)),
            Step::Call => {}
        }
        events
    }

    fn check_ready(&self) -> Result<(), String> {
        if self.my_call.is_empty() || self.my_grid.is_empty() {
            return Err("Enter your callsign and grid in Settings first".into());
        }
        Ok(())
    }

    fn enable(&mut self, now_ms: u64) {
        self.enabled = true;
        self.tries = 0;
        self.active_ms = now_ms;
        self.answered = None;
    }

    /// The contact is complete. In CQ mode the next one begins, or CQ.
    fn finish(&mut self, now_ms: u64) -> Option<Event> {
        self.retire();
        if self.cq_mode {
            // Another caller may still be found in this period, so do not
            // hurry to send CQ.
            self.answered = None;
            self.start_next(now_ms);
            return None;
        }
        self.stop();
        Some(Event::Stopped("Contact complete".into()))
    }

    fn is_me(&self, call: &str) -> bool {
        !call.is_empty() && base_call(call) == base_call(&self.my_call)
    }

    /// Choose our next message from what the station just sent us.
    fn advance(&mut self, payload: Payload, h: &Heard, grid: &str, now_ms: u64) -> Vec<Event> {
        let Some(c) = &mut self.contact else { return Vec::new() };
        if !grid.is_empty() {
            c.grid = grid.into();
        }
        let mut events = Vec::new();
        if payload == Payload::Bye && c.sent.is_some() {
            events.extend(log(c, now_ms));
            events.extend(self.finish(now_ms));
            return events;
        }
        let Some(step) = c.reply_to(payload) else { return events };
        if step == Step::Bye {
            events.extend(log(c, now_ms));
        }
        c.hear(h, grid);
        if c.step != step {
            c.step = step;
            self.tries = 0;
            self.active_ms = now_ms;
        }
        events
    }

    fn message(&self) -> String {
        let me = &self.my_call;
        let me_standard = is_standard(me);
        let Some(c) = &self.contact else {
            return match (self.cq_mode, me_standard) {
                (false, _) => String::new(),
                (true, true) => format!("CQ {me} {}", self.my_grid),
                (true, false) => format!("CQ {me}"),
            };
        };
        let him = if is_standard(&c.call) { c.call.clone() } else { format!("<{}>", c.call) };
        let n = report_value(c);
        if me_standard {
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
                let (message, events) = tx.next(now);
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
        a.call_cq(true, 0).unwrap();
        b.answer(0, &heard("CQ K1ABC FN42", -5), 0).unwrap();
        let (sent, log_a, log_b) = run(&mut a, &mut b, 1, 10, &[]);
        assert_eq!(
            sent,
            [
                "K1ABC W9XYZ EN37", "W9XYZ K1ABC -12", "K1ABC W9XYZ R-05", "W9XYZ K1ABC RR73", "K1ABC W9XYZ 73",
                "CQ K1ABC FN42", "CQ K1ABC FN42", "CQ K1ABC FN42"
            ]
        );
        assert_eq!(a.status().next, "CQ K1ABC FN42");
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
            a.call_cq(true, 0).unwrap();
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
            a.call_cq(true, 0).unwrap();
            let cq = a.status().next;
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
        a.call_cq(true, 41 * P).unwrap();
        let (sent, ..) = run(&mut a, &mut b, 41, 80, &[]);
        assert_eq!(sent.len(), 40);
        a.stop();
        assert!(a.next(200 * P).0.is_none());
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
        assert!(engine("", "").call_cq(true, 0).is_err());
        assert!(a.answer(0, &heard("K1ABC <...> 73", 0), 0).is_err());
        assert!(a.answer(0, &heard("CQ K1ABC FN42", 0), 0).is_err());
        a.call_cq(true, 0).unwrap();
        // Doubtful, not to us, leftovers from an earlier contact, our own period.
        a.heard(1, &[Heard { doubtful: true, ..heard("K1ABC W9XYZ EN37", 0) }], 0);
        a.heard(1, &[heard("N0AA W9XYZ EN37", 0), heard("K1ABC W9XYZ 73", 0), heard("K1ABC W9XYZ RR73", 0)], 0);
        a.heard(2, &[heard("K1ABC W9XYZ EN37", 0)], 0);
        assert_eq!(a.status().call, "");
        // Two callers: the first is worked, the second does not disturb it.
        a.heard(3, &[heard("K1ABC W9XYZ EN37", -3), heard("K1ABC N0AA EN10", 5)], 0);
        assert_eq!(a.status().next, "W9XYZ K1ABC -03");
        assert!(a.answered(3) && !a.answered(5));
        // A stray RR73 before any report must not log.
        assert!(a.heard(5, &[heard("K1ABC W9XYZ RR73", 0)], 0).is_empty());
        // Nothing goes out after stopping, whatever arrives.
        a.stop();
        a.heard(5, &[heard("K1ABC W9XYZ R-10", 0)], 0);
        assert!(a.next(0).0.is_none() && !a.is_our_period(4));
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
            let (m, e) = a.next((period + 1) * P);
            events.extend(e);
            if let Some(m) = m {
                events.extend(a.sent((period + 1) * P + 13_000));
                sent.push(m);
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
        a.call_cq(true, 0).unwrap();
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
        assert_eq!(a.next(19 * P).0.unwrap(), "VE3AA K1ABC FN42");
        a.sent(19 * P);
        a.heard(20, &[heard("K1ABC VE3AA -01", 0)], 20 * P);
        assert_eq!(a.next(21 * P).0.unwrap(), "VE3AA K1ABC R+00");
        a.sent(21 * P);
        a.heard(22, &[heard("K1ABC VE3AA RR73", 0)], 22 * P);
        assert_eq!(a.next(23 * P).0.unwrap(), "VE3AA K1ABC 73");
        a.sent(23 * P);
        assert_eq!((a.status().next.as_str(), a.is_our_period(24)), ("CQ K1ABC FN42", true));
    }

    #[test]
    fn drops_callers_who_go_away() {
        let mut a = engine("K1ABC", "FN42");
        a.call_cq(true, 0).unwrap();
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
        a.contact = None;
        assert_eq!(a.next(60 * P).0.unwrap(), "CQ K1ABC FN42");
    }

    #[test]
    fn repeats_a_lost_rr73_but_logs_once() {
        let mut a = engine("K1ABC", "FN42");
        a.call_cq(true, 0).unwrap();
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

    #[test]
    fn logs_by_hand_only_once() {
        let mut a = engine("K1ABC", "FN42");
        assert!(a.log_now(0).is_none());
        a.answer(0, &heard("CQ W9XYZ EN37", -5), 0).unwrap();
        assert_eq!(a.log_now(5).unwrap().call, "W9XYZ");
        assert!(a.log_now(6).is_none());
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
