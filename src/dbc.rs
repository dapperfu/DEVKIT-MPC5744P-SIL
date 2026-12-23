//! A small DBC reader and the decoded signal table the CAN window shows.
//!
//! It reads `BO_` messages, their `SG_` signals (Intel and Motorola, signed or
//! unsigned, simple multiplexing) and `VAL_` value tables. Everything else in
//! the file is skipped.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Instant;

/// Bit 31 of a DBC message id marks an extended (29-bit) frame.
pub const EXT_FLAG: u32 = 0x8000_0000;

#[derive(Debug, Clone, PartialEq)]
pub enum Mux {
    None,
    /// This signal selects which multiplexed signals are present.
    Selector,
    /// Present when the selector equals this value.
    Value(u64),
}

#[derive(Debug, Clone)]
pub struct Signal {
    pub name: String,
    pub start: u32,
    pub len: u32,
    pub intel: bool,
    pub signed: bool,
    pub factor: f64,
    pub offset: f64,
    pub unit: String,
    pub mux: Mux,
    pub values: BTreeMap<i64, String>,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub id: u32,
    pub name: String,
    pub signals: Vec<Signal>,
}

#[derive(Debug, Default)]
pub struct Dbc {
    /// Keyed by the DBC id: 11-bit ids as they are, 29-bit ids with EXT_FLAG.
    pub messages: BTreeMap<u32, Message>,
}

impl Dbc {
    pub fn parse(text: &str) -> Result<Dbc, String> {
        let mut dbc = Dbc::default();
        let mut current: Option<u32> = None;
        for (n, line) in text.lines().enumerate() {
            let t = line.trim();
            let err = |what: &str| format!("line {}: {what}: {t}", n + 1);
            if let Some(rest) = t.strip_prefix("BO_ ") {
                // BO_ 291 Name: 8 Node
                let mut p = rest.split_whitespace();
                let id: u32 = p.next().and_then(|s| s.parse().ok()).ok_or_else(|| err("bad id"))?;
                let name = p.next().ok_or_else(|| err("no name"))?.trim_end_matches(':');
                dbc.messages.insert(
                    id,
                    Message { id, name: name.to_string(), signals: Vec::new() },
                );
                current = Some(id);
            } else if let Some(rest) = t.strip_prefix("SG_ ") {
                let sig = parse_signal(rest).ok_or_else(|| err("bad signal"))?;
                let id = current.ok_or_else(|| err("signal outside a message"))?;
                dbc.messages.get_mut(&id).expect("current message").signals.push(sig);
            } else if let Some(rest) = t.strip_prefix("VAL_ ") {
                parse_values(rest, &mut dbc);
            } else if t.is_empty() {
                current = None;
            }
        }
        if dbc.messages.is_empty() {
            return Err("no BO_ messages found".into());
        }
        Ok(dbc)
    }
}

/// `Name [M|mN] : start|len@order sign (factor,offset) [min|max] "unit" receivers`
fn parse_signal(rest: &str) -> Option<Signal> {
    let (head, body) = rest.split_once(':')?;
    let mut h = head.split_whitespace();
    let name = h.next()?.to_string();
    let mux = match h.next() {
        None => Mux::None,
        Some("M") => Mux::Selector,
        Some(m) => Mux::Value(m.strip_prefix('m')?.trim_end_matches('M').parse().ok()?),
    };
    let body = body.trim();
    let (layout, body) = body.split_once(char::is_whitespace)?;
    let (start, layout) = layout.split_once('|')?;
    let (len, order) = layout.split_once('@')?;
    let mut oc = order.chars();
    let intel = oc.next()? == '1';
    let signed = oc.next()? == '-';
    let (scale, body) = body.trim().strip_prefix('(')?.split_once(')')?;
    let (factor, offset) = scale.split_once(',')?;
    let unit = body.split('"').nth(1).unwrap_or("").to_string();
    Some(Signal {
        name,
        start: start.parse().ok()?,
        len: len.parse().ok()?,
        intel,
        signed,
        factor: factor.trim().parse().ok()?,
        offset: offset.trim().parse().ok()?,
        unit,
        mux,
        values: BTreeMap::new(),
    })
}

/// `VAL_ 291 Mode 0 "Off" 1 "On" ;`
fn parse_values(rest: &str, dbc: &mut Dbc) {
    let mut p = rest.splitn(3, char::is_whitespace);
    let (Some(id), Some(sig), Some(list)) = (p.next(), p.next(), p.next()) else {
        return;
    };
    let Some(msg) = id.parse().ok().and_then(|id: u32| dbc.messages.get_mut(&id)) else {
        return;
    };
    let Some(sig) = msg.signals.iter_mut().find(|s| s.name == sig) else {
        return;
    };
    let parts: Vec<&str> = list.split('"').collect();
    for pair in parts.chunks(2) {
        if let [num, text] = pair {
            if let Ok(v) = num.trim().parse() {
                sig.values.insert(v, text.to_string());
            }
        }
    }
}

fn bit(data: &[u8], b: u32) -> u64 {
    data.get((b / 8) as usize).map_or(0, |byte| ((byte >> (b % 8)) & 1) as u64)
}

impl Signal {
    /// The raw value, sign-extended when the signal is signed.
    pub fn raw(&self, data: &[u8]) -> i128 {
        let mut raw: u64 = 0;
        if self.intel {
            for i in 0..self.len {
                raw |= bit(data, self.start + i) << i;
            }
        } else {
            let mut b = self.start;
            for _ in 0..self.len {
                raw = (raw << 1) | bit(data, b);
                b = if b % 8 == 0 { b + 15 } else { b - 1 };
            }
        }
        if self.signed && self.len > 0 && self.len < 64 && raw >> (self.len - 1) & 1 == 1 {
            raw as i128 - (1i128 << self.len)
        } else {
            raw as i128
        }
    }

    pub fn physical(&self, data: &[u8]) -> f64 {
        self.raw(data) as f64 * self.factor + self.offset
    }

    /// The value as shown: its VAL_ text if it has one, else number and unit.
    pub fn display(&self, data: &[u8]) -> String {
        let raw = self.raw(data);
        if let Some(text) = i64::try_from(raw).ok().and_then(|r| self.values.get(&r)) {
            return text.clone();
        }
        let v = self.physical(data);
        let num = if self.factor.fract() == 0.0 && self.offset.fract() == 0.0 {
            format!("{v:.0}")
        } else {
            format!("{v:.3}")
        };
        if self.unit.is_empty() { num } else { format!("{num} {}", self.unit) }
    }
}

/// One frame read from the CAN log.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Log timestamp, in seconds.
    pub t: f64,
    /// As a DBC id: EXT_FLAG set on 29-bit frames.
    pub id: u32,
    pub data: Vec<u8>,
}

/// Parses a `candump -l` line, `(1697535023.000000) can0 123#1122`.
pub fn parse_log_frame(log: &str) -> Option<Frame> {
    let mut parts = log.split_whitespace();
    let t = parts.next()?.trim_matches(|c| c == '(' || c == ')').parse().ok()?;
    let _iface = parts.next()?;
    let (id, rest) = parts.next()?.split_once('#')?;
    let ext = id.len() > 3;
    let id = u32::from_str_radix(id, 16).ok()? | if ext { EXT_FLAG } else { 0 };
    if rest.starts_with('R') {
        return None;
    }
    let hex: String = rest
        .strip_prefix('#')
        .map_or(rest, |fd| fd.get(1..).unwrap_or(""))
        .chars()
        .filter(|c| *c != '.')
        .collect();
    if hex.len() % 2 != 0 {
        return None;
    }
    let data = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(Frame { t, id, data })
}

/// What the table knows about one message.
#[derive(Default)]
pub struct MsgState {
    pub data: Vec<u8>,
    /// Timestamps of the last frames, for the rate.
    stamps: VecDeque<f64>,
    pub count: u64,
    /// Per signal: the value last shown and when it last changed.
    pub last: HashMap<String, (String, Instant)>,
}

impl MsgState {
    /// Frames per second over the last two seconds of log time.
    pub fn rate(&self) -> Option<f64> {
        let (first, last) = (self.stamps.front()?, self.stamps.back()?);
        (self.stamps.len() >= 2 && last > first)
            .then(|| (self.stamps.len() - 1) as f64 / (last - first))
    }
}

/// The DBC and the latest decoded state of every message in it.
pub struct Decoder {
    pub dbc: Dbc,
    pub name: String,
    pub state: HashMap<u32, MsgState>,
}

impl Decoder {
    pub fn new(dbc: Dbc, name: String) -> Self {
        Self { dbc, name, state: HashMap::new() }
    }

    pub fn feed(&mut self, frame: &Frame) {
        let Some(msg) = self.dbc.messages.get(&frame.id) else {
            return;
        };
        let st = self.state.entry(frame.id).or_default();
        st.count += 1;
        st.stamps.push_back(frame.t);
        while st.stamps.len() > 2 && frame.t - st.stamps.front().copied().unwrap_or(0.0) > 2.0 {
            st.stamps.pop_front();
        }
        let now = Instant::now();
        let selector = msg
            .signals
            .iter()
            .find(|s| s.mux == Mux::Selector)
            .map(|s| s.raw(&frame.data));
        for sig in &msg.signals {
            if let Mux::Value(v) = sig.mux {
                if selector != Some(v as i128) {
                    continue;
                }
            }
            let text = sig.display(&frame.data);
            match st.last.get_mut(&sig.name) {
                Some((old, _)) if *old == text => {}
                Some(entry) => *entry = (text, now),
                // First sighting is not a change.
                None => {
                    st.last.insert(sig.name.clone(), (text, now - std::time::Duration::from_secs(10)));
                }
            }
        }
        st.data = frame.data.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DBC: &str = r#"
VERSION ""

BO_ 291 Status: 8 Board
 SG_ Mode : 0|4@1+ (1,0) [0|15] "" Host
 SG_ Temp : 8|16@1- (0.1,-40) [-40|125] "degC" Host
 SG_ Big : 39|12@0+ (1,0) [0|4095] "" Host

BO_ 2147484416 Ext: 2 Board
 SG_ Sel M : 0|8@1+ (1,0) [0|255] "" Host
 SG_ A m1 : 8|8@1+ (1,0) [0|255] "" Host
 SG_ B m2 : 8|8@1+ (1,0) [0|255] "" Host

VAL_ 291 Mode 0 "Off" 1 "On" ;
"#;

    #[test]
    fn parse_and_decode() {
        let dbc = Dbc::parse(DBC).unwrap();
        let m = &dbc.messages[&291];
        assert_eq!(m.signals.len(), 3);
        let data = [0x01, 0x10, 0x00, 0x00, 0xAB, 0xC0, 0, 0];
        assert_eq!(m.signals[0].display(&data), "On");
        assert_eq!(m.signals[1].display(&data), "-38.400 degC");
        assert_eq!(m.signals[2].raw(&data), 0xABC);
        assert!(dbc.messages.contains_key(&(0x300 | EXT_FLAG)));
    }

    #[test]
    fn log_frames_and_mux() {
        let f = parse_log_frame("(1.500000) can0 00000300#0207").unwrap();
        assert_eq!(f.id, 0x300 | EXT_FLAG);
        let mut d = Decoder::new(Dbc::parse(DBC).unwrap(), "t".into());
        d.feed(&f);
        let st = &d.state[&f.id];
        assert!(st.last.contains_key("B") && !st.last.contains_key("A"));
        d.feed(&parse_log_frame("(2.000000) can0 00000300#0208").unwrap());
        assert_eq!(d.state[&f.id].rate(), Some(2.0));
    }
}
