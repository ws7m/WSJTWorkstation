//! Understanding decoded messages, and filtering the list.

/// What a message to another station says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Payload {
    /// A first call, with or without a grid.
    Call,
    /// Signal report.
    Report(i32),
    /// "R" and a signal report.
    RogerReport(i32),
    Rrr,
    Rr73,
    Bye,
    /// Anything else, such as free text or a contest exchange.
    #[default]
    Other,
}

/// The parts of a standard message such as "CQ POTA K1ABC FN42".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Parsed {
    pub cq: bool,
    /// What follows CQ, such as "POTA" or "DX".
    pub cq_tag: String,
    /// Station being called; empty for CQ.
    pub to: String,
    /// Station transmitting; empty if the message does not say.
    pub from: String,
    pub grid: String,
    pub payload: Payload,
}

fn is_grid(w: &str) -> bool {
    let b = w.as_bytes();
    b.len() == 4
        && b[..2].iter().all(|c| (b'A'..=b'R').contains(c))
        && b[2..].iter().all(u8::is_ascii_digit)
        && w != "RR73"
}

/// A signal report such as "-07" or "+12".
fn report(w: &str) -> Option<i32> {
    (w.len() == 3 && w.starts_with(['+', '-'])).then(|| w.parse().ok())?
}

/// The callsign in a word, without the brackets that mark a decoded hash.
fn call(w: &str) -> Option<&str> {
    let w = w.trim_start_matches('<').trim_end_matches('>');
    let ok = w.len() >= 3
        && w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'/')
        && w.bytes().any(|b| b.is_ascii_digit())
        && w.bytes().any(|b| b.is_ascii_alphabetic());
    (ok && !is_grid(w) && w != "RR73").then_some(w)
}

pub fn parse(message: &str) -> Parsed {
    let words: Vec<&str> = message.split_whitespace().collect();
    let mut p = Parsed::default();
    if matches!(words.first(), Some(&"CQ" | &"QRZ" | &"DE")) {
        p.cq = words[0] != "DE";
        let mut rest = &words[1..];
        // A tag is one to four letters, or three digits (a frequency in kHz).
        if let [tag, next, ..] = rest
            && call(tag).is_none()
            && call(next).is_some()
        {
            p.cq_tag = tag.to_string();
            rest = &rest[1..];
        }
        p.from = rest.first().and_then(|w| call(w)).unwrap_or("").to_string();
        p.grid = rest.get(1).filter(|w| is_grid(w)).unwrap_or(&"").to_string();
    } else if let [to, from, ..] = words[..]
        && (call(to).is_some() || to == "<...>")
        && (call(from).is_some() || from == "<...>")
    {
        p.to = call(to).unwrap_or("").to_string();
        p.from = call(from).unwrap_or("").to_string();
        if words.len() > 2 {
            p.grid = words.last().filter(|w| is_grid(w)).unwrap_or(&"").to_string();
        }
        p.payload = match words[2..] {
            [] => Payload::Call,
            [w] if is_grid(w) => Payload::Call,
            ["RRR"] => Payload::Rrr,
            ["RR73"] => Payload::Rr73,
            ["73"] => Payload::Bye,
            [w] => match (w.strip_prefix('R'), report(w)) {
                (_, Some(n)) => Payload::Report(n),
                (Some(rest), _) => report(rest).map_or(Payload::Other, Payload::RogerReport),
                _ => Payload::Other,
            },
            _ => Payload::Other,
        };
    }
    p
}

/// A callsign without prefixes or suffixes such as "/P" or "VP2E/".
pub fn base_call(call: &str) -> &str {
    call.split('/').max_by_key(|p| p.len()).unwrap_or(call)
}

/// Is this message addressed to the given station?
pub fn is_to(p: &Parsed, my_call: &str) -> bool {
    !my_call.is_empty() && !p.to.is_empty() && base_call(&p.to).eq_ignore_ascii_case(base_call(my_call))
}

/// What to show in the band activity list.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    pub cq: bool,
    pub pota: bool,
    /// Callsigns or other text, separated by commas or spaces. A message
    /// matches if it contains any of them.
    pub text: String,
}

impl Filter {
    /// Only what matches, even if a station is calling us: those have a list
    /// of their own.
    pub fn shows(&self, message: &str, p: &Parsed) -> bool {
        let text = self.text.to_uppercase();
        let mut words = text.split([',', ';', ' ', '\t']).filter(|w| !w.is_empty()).peekable();
        (!self.cq || p.cq)
            && (!self.pota || p.cq_tag == "POTA")
            && (words.peek().is_none() || words.any(|w| message.contains(w)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_messages() {
        let check = |m: &str, cq: bool, tag: &str, to: &str, from: &str, grid: &str| {
            let p = parse(m);
            assert_eq!(
                (p.cq, p.cq_tag.as_str(), p.to.as_str(), p.from.as_str(), p.grid.as_str()),
                (cq, tag, to, from, grid),
                "{m}"
            );
        };
        check("CQ KD4UWU EL96", true, "", "", "KD4UWU", "EL96");
        check("CQ POTA KC3PCZ EM63", true, "POTA", "", "KC3PCZ", "EM63");
        check("CQ DX N9SES EN61", true, "DX", "", "N9SES", "EN61");
        check("CQ 290 K1ABC FN42", true, "290", "", "K1ABC", "FN42");
        check("CQ W1AW/5LA", true, "", "", "W1AW/5LA", "");
        check("9Z4A K0AXX EM20", false, "", "9Z4A", "K0AXX", "EM20");
        check("KF0NKS WS0DAK RR73", false, "", "KF0NKS", "WS0DAK", "");
        check("K1ABC W9XYZ R EN37", false, "", "K1ABC", "W9XYZ", "EN37");
        check("<W1AW/5LA> K2AL FN20", false, "", "W1AW/5LA", "K2AL", "FN20");
        check("W1AW/7 <...> 73", false, "", "W1AW/7", "", "");
        check("TNX BOB 73 GL", false, "", "", "", "");
        check("", false, "", "", "", "");
    }

    #[test]
    fn reads_payloads() {
        for (m, payload) in [
            ("K1ABC W9XYZ EN37", Payload::Call),
            ("<K1ABC> W1AW/5LA", Payload::Call),
            ("K1ABC W9XYZ -07", Payload::Report(-7)),
            ("K1ABC W9XYZ +12", Payload::Report(12)),
            ("K1ABC W9XYZ R-07", Payload::RogerReport(-7)),
            ("K1ABC W9XYZ RRR", Payload::Rrr),
            ("K1ABC W9XYZ RR73", Payload::Rr73),
            ("K1ABC W9XYZ 73", Payload::Bye),
            ("K1ABC W9XYZ R EN37", Payload::Other),
            ("K1ABC W9XYZ 599 123", Payload::Other),
            ("CQ W9XYZ EN37", Payload::Other),
        ] {
            assert_eq!(parse(m).payload, payload, "{m}");
        }
    }

    #[test]
    fn filters() {
        let shows = |f: &Filter, m: &str| f.shows(m, &parse(m));
        let cq = Filter { cq: true, ..Default::default() };
        assert!(shows(&cq, "CQ W9XYZ EN37") && !shows(&cq, "N0AA W9XYZ EN37"));
        assert!(!shows(&cq, "K1ABC W9XYZ -10"));
        let pota = Filter { pota: true, ..Default::default() };
        assert!(shows(&pota, "CQ POTA W9XYZ EN37") && !shows(&pota, "CQ W9XYZ EN37") && !shows(&pota, "K1ABC W9XYZ EN37"));
        for list in ["w9xyz,VE3AA", " W9XYZ , ve3aa, ", "W9XYZ VE3AA"] {
            let f = Filter { text: list.into(), ..Default::default() };
            assert!(shows(&f, "CQ W9XYZ EN37") && shows(&f, "N0AA VE3AA -10") && !shows(&f, "K1ABC N0AA -10"), "{list}");
        }
        assert!(shows(&Filter { text: " , ".into(), ..Default::default() }, "CQ N0AA EN37"));
        let text = Filter { text: "ve3 xyz".into(), ..Default::default() };
        assert!(shows(&text, "CQ W9XYZ EN37") && shows(&text, "CQ VE3AA FN03") && !shows(&text, "CQ N0AA EN37"));
        assert!(shows(&Filter::default(), "TNX BOB 73 GL"));
    }
}
