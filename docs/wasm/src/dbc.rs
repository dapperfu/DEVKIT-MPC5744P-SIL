//! CAN databases (.dbc): what the frames on the bus mean.

use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Unsigned,
    Signed,
    Float,
    Double,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mux {
    /// In every frame.
    None,
    /// Selects the others.
    Selector,
    /// Only in frames whose selector has this value.
    When(u64),
}

#[derive(Clone, Debug)]
pub struct Signal {
    pub name: String,
    pub unit: String,
    pub comment: String,
    start: usize,
    length: usize,
    little_endian: bool,
    kind: Kind,
    factor: f64,
    offset: f64,
    mux: Mux,
    /// Names of raw values.
    names: BTreeMap<i64, String>,
}

#[derive(Clone, Debug, Default)]
pub struct Message {
    pub name: String,
    pub comment: String,
    pub signals: Vec<Signal>,
}

#[derive(Clone, Debug, Default)]
pub struct Dbc {
    pub name: String,
    /// By identifier and whether it is an extended one.
    messages: BTreeMap<(u32, bool), Message>,
}

/// A part of a DBC file: `"text"` or a word. `:`, `;`, `,`, `|`, `@`, `(`, `)`, `[` and `]` stand alone.
#[derive(Clone, Debug, PartialEq)]
enum Token {
    Word(String),
    Text(String),
}

fn tokens(text: &str) -> Result<Vec<(Token, bool)>, String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    // Whether the next token is the first of its line.
    let mut first = true;
    while let Some(c) = chars.next() {
        if c == '\n' {
            first = true;
        } else if c.is_whitespace() {
        } else if c == '"' {
            let mut s = String::new();
            loop {
                match chars.next() {
                    Some('\\') if chars.peek() == Some(&'"') => s.extend(chars.next()),
                    Some('"') => break,
                    Some(c) => s.push(c),
                    None => return Err("a text without its closing quote".into()),
                }
            }
            out.push((Token::Text(s), first));
            first = false;
        } else {
            let single = |c: char| ":;,|@()[]".contains(c);
            let mut s = String::from(c);
            if !single(c) {
                while let Some(n) = chars.next_if(|n| !n.is_whitespace() && !single(*n) && *n != '"') {
                    s.push(n);
                }
            }
            out.push((Token::Word(s), first));
            first = false;
        }
    }
    Ok(out)
}

/// Reads tokens of one statement.
struct Reader<'a> {
    tokens: &'a [(Token, bool)],
    at: usize,
}

impl Reader<'_> {
    fn next(&mut self) -> Option<&Token> {
        self.at += 1;
        self.tokens.get(self.at - 1).map(|t| &t.0)
    }
    fn word(&mut self) -> Result<String, String> {
        match self.next() {
            Some(Token::Word(w)) => Ok(w.clone()),
            other => Err(format!("a word is missing, found {other:?}")),
        }
    }
    fn text(&mut self) -> Result<String, String> {
        match self.next() {
            Some(Token::Text(t)) => Ok(t.clone()),
            other => Err(format!("a text is missing, found {other:?}")),
        }
    }
    fn number<T: std::str::FromStr>(&mut self) -> Result<T, String> {
        let w = self.word()?;
        w.parse().map_err(|_| format!("{w:?} is not a number here"))
    }
    fn expect(&mut self, what: &str) -> Result<(), String> {
        let w = self.word()?;
        if w == what { Ok(()) } else { Err(format!("{what:?} expected, found {w:?}")) }
    }
    /// The identifier in a file has bit 31 set for an extended one.
    fn id(&mut self) -> Result<(u32, bool), String> {
        let id: u32 = self.number()?;
        Ok((id & 0x1FFF_FFFF, id & 0x8000_0000 != 0))
    }
}

impl Dbc {
    pub fn parse(name: &str, bytes: &[u8]) -> Result<Self, String> {
        // Older tools write Latin-1.
        let text = match std::str::from_utf8(bytes) {
            Ok(t) => t.trim_start_matches('\u{FEFF}').to_string(),
            Err(_) => bytes.iter().map(|b| char::from(*b)).collect(),
        };
        let tokens = tokens(&text)?;
        let mut dbc = Self { name: name.into(), ..Self::default() };
        let mut current = None;
        // A statement starts with its keyword at the start of a line.
        let starts: Vec<usize> = (0..tokens.len()).filter(|i| tokens[*i].1).collect();
        for (n, at) in starts.iter().enumerate() {
            let end = starts.get(n + 1).copied().unwrap_or(tokens.len());
            let mut r = Reader { tokens: &tokens[*at..end], at: 0 };
            // Texts and value tables may go on over several lines.
            let rest = Reader { tokens: &tokens[*at..], at: 0 };
            let Ok(keyword) = r.word() else { continue };
            // A lone keyword is an entry of the NS_ list.
            if r.tokens.len() < 2 {
                continue;
            }
            let done = match keyword.as_str() {
                "BO_" => dbc.message(r).map(|id| current = id),
                "SG_" => match current.and_then(|id| dbc.messages.get_mut(&id)) {
                    Some(m) => signal(r).map(|s| m.signals.push(s)),
                    None => Ok(()),
                },
                "CM_" => dbc.comment(rest),
                "VAL_" => dbc.value_names(rest),
                "SIG_VALTYPE_" => dbc.value_type(r),
                _ => Ok(()),
            };
            done.map_err(|e| format!("{keyword}: {e}"))?;
        }
        if dbc.messages.is_empty() {
            return Err("there is no message in this file".into());
        }
        Ok(dbc)
    }

    fn message(&mut self, mut r: Reader) -> Result<Option<(u32, bool)>, String> {
        let raw: u32 = r.number()?;
        // Holds the signals that belong to no message.
        if raw == 0xC000_0000 {
            return Ok(None);
        }
        let id = (raw & 0x1FFF_FFFF, raw & 0x8000_0000 != 0);
        let name = r.word()?;
        r.expect(":")?;
        self.messages.insert(id, Message { name, ..Message::default() });
        Ok(Some(id))
    }

    fn signal_of(&mut self, r: &mut Reader) -> Result<Option<&mut Signal>, String> {
        let id = r.id()?;
        let name = r.word()?;
        Ok(self.messages.get_mut(&id).and_then(|m| m.signals.iter_mut().find(|s| s.name == name)))
    }

    fn comment(&mut self, mut r: Reader) -> Result<(), String> {
        r.next();
        // `CM_ "text";` is about the whole file.
        let Some(Token::Word(of)) = r.next().cloned() else { return Ok(()) };
        match of.as_str() {
            "BO_" => {
                let id = r.id()?;
                let text = r.text()?;
                if let Some(m) = self.messages.get_mut(&id) {
                    m.comment = text;
                }
            }
            "SG_" => {
                let at = r.at;
                r.at += 2;
                let text = r.text()?;
                r.at = at;
                if let Some(s) = self.signal_of(&mut r)? {
                    s.comment = text;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn value_names(&mut self, mut r: Reader) -> Result<(), String> {
        r.next();
        // Without an identifier it is about an environment variable.
        if !matches!(r.tokens.get(1), Some((Token::Word(w), _)) if w.parse::<u32>().is_ok()) {
            return Ok(());
        }
        let at = r.at;
        r.at += 2;
        let mut names = BTreeMap::new();
        loop {
            let w = r.word()?;
            if w == ";" {
                break;
            }
            let value: f64 = w.parse().map_err(|_| format!("{w:?} is not a number here"))?;
            names.insert(value as i64, r.text()?);
        }
        r.at = at;
        if let Some(s) = self.signal_of(&mut r)? {
            s.names = names;
        }
        Ok(())
    }

    fn value_type(&mut self, mut r: Reader) -> Result<(), String> {
        let kinds = [None, Some((Kind::Float, 32)), Some((Kind::Double, 64))];
        let at = r.at;
        r.at += 2;
        let mut n = r.word()?;
        if n == ":" {
            n = r.word()?;
        }
        r.at = at;
        let kind = n.parse::<usize>().ok().and_then(|n| kinds.get(n).copied().flatten());
        if let (Some((kind, bits)), Some(s)) = (kind, self.signal_of(&mut r)?) {
            if s.length != bits {
                return Err(format!("{} has {} bits, not {bits}", s.name, s.length));
            }
            s.kind = kind;
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn message_of(&self, id: u32, extended: bool) -> Option<&Message> {
        self.messages.get(&(id, extended))
    }
}

/// `SG_ name [M|m2] : 15|16@0+ (1,0) [0|4095] "unit" receiver`
fn signal(mut r: Reader) -> Result<Signal, String> {
    let name = r.word()?;
    let mut mux = Mux::None;
    let mut w = r.word()?;
    if w != ":" {
        // m2M both is selected and selects; its own selection counts here.
        mux = match w.strip_prefix('m') {
            Some(n) => {
                let n = n.trim_end_matches('M');
                Mux::When(n.parse().map_err(|_| format!("{name}: multiplexer {w:?}"))?)
            }
            None if w == "M" => Mux::Selector,
            None => return Err(format!("{name}: {w:?} before the colon")),
        };
        w = r.word()?;
    }
    if w != ":" {
        return Err(format!("{name}: a colon is missing"));
    }
    let start = r.number()?;
    r.expect("|")?;
    let length = r.number()?;
    r.expect("@")?;
    let (little_endian, kind) = match r.word()?.as_str() {
        "1+" => (true, Kind::Unsigned),
        "1-" => (true, Kind::Signed),
        "0+" => (false, Kind::Unsigned),
        "0-" => (false, Kind::Signed),
        w => return Err(format!("{name}: byte order and sign {w:?}")),
    };
    if !(1..=64).contains(&length) || start >= 512 {
        return Err(format!("{name}: {length} bits at bit {start}"));
    }
    r.expect("(")?;
    let factor = r.number()?;
    r.expect(",")?;
    let offset = r.number()?;
    r.expect(")")?;
    r.expect("[")?;
    while r.word()? != "]" {}
    let unit = r.text()?;
    Ok(Signal {
        name,
        unit,
        comment: String::new(),
        start,
        length,
        little_endian,
        kind,
        factor,
        offset,
        mux,
        names: BTreeMap::new(),
    })
}

impl Signal {
    /// The bits as they are in the frame, or None if it is too short.
    fn raw(&self, data: &[u8]) -> Option<u64> {
        let mut raw = 0;
        let mut at = self.start;
        for i in 0..self.length {
            let bit = u64::from(data.get(at / 8)? >> (at % 8) & 1);
            if self.little_endian {
                raw |= bit << i;
                at += 1;
            } else {
                // From the most significant bit down, on to the next byte.
                raw = raw << 1 | bit;
                at = if at % 8 == 0 { at + 15 } else { at - 1 };
            }
        }
        Some(raw)
    }

    /// The value as text, with its name if it has one, and without the unit.
    fn value(&self, raw: u64) -> String {
        let free = 64 - self.length;
        let signed = ((raw << free) as i64) >> free;
        let number = match self.kind {
            Kind::Unsigned => raw as f64,
            Kind::Signed => signed as f64,
            Kind::Float => f64::from(f32::from_bits(raw as u32)),
            Kind::Double => f64::from_bits(raw),
        };
        let key = if self.kind == Kind::Signed { signed } else { raw as i64 };
        if let (Kind::Unsigned | Kind::Signed, Some(name)) = (self.kind, self.names.get(&key)) {
            return name.clone();
        }
        if (self.factor, self.offset) == (1.0, 0.0) {
            match self.kind {
                Kind::Unsigned => return raw.to_string(),
                Kind::Signed => return signed.to_string(),
                _ => {}
            }
        }
        let v = number * self.factor + self.offset;
        // Without the rounding error of a factor such as 0.1.
        let rounded = (v * 1e9).round() / 1e9;
        if v.abs() < 1e6 && rounded != 0.0 { rounded.to_string() } else { v.to_string() }
    }
}

impl Message {
    /// The signals in a frame with their values.
    pub fn decode(&self, data: &[u8]) -> Vec<(&Signal, String)> {
        let selector = self.signals.iter().find(|s| s.mux == Mux::Selector).and_then(|s| s.raw(data));
        self.signals
            .iter()
            .filter(|s| match s.mux {
                Mux::When(n) => selector == Some(n),
                _ => true,
            })
            .filter_map(|s| Some((s, s.value(s.raw(data)?))))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"VERSION ""
NS_ :
	CM_
	VAL_
	SIG_VALTYPE_
BS_:
BU_: A B
BO_ 256 Mixed: 8 A
 SG_ Intel : 4|12@1+ (0.1,-40) [0|100] "degC" B
 SG_ Motorola : 23|16@0- (1,0) [0|0] "" A,B
 SG_ Speed : 32|32@1- (1,0) [0|0] "m/s" B

BO_ 2147483649 Muxed: 3 A
 SG_ Page M : 0|8@1+ (1,0) [0|1] "" B
 SG_ First m0 : 8|8@1- (1,0) [0|0] "" B
 SG_ Second m1 : 8|16@1+ (2,0) [0|0] "" B
BO_ 3221225472 VECTOR__INDEPENDENT_SIG_MSG: 0 Vector__XXX
 SG_ Orphan : 0|8@1+ (1,0) [0|0] "" Vector__XXX
CM_ "whole file; with a semicolon";
CM_ BU_ A "node";
CM_ SG_ 256 Intel "two
SG_ lines, \"quoted\"";
VAL_ 2147483649 First -1 "Minus" 0 "Zero" ;
VAL_ Env 0 "x" ;
SIG_VALTYPE_ 256 Speed : 1;
"#;

    fn text(d: &Dbc, id: u32, ext: bool, data: &[u8]) -> String {
        let m = d.message_of(id, ext).unwrap();
        m.decode(data).iter().map(|(s, v)| format!("{}={v}{}", s.name, s.unit)).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn decodes() {
        let d = Dbc::parse("t", FILE.as_bytes()).unwrap();
        assert_eq!(d.len(), 2);
        let mut data = vec![0x30, 0x12, 0xFF, 0xFE];
        data.extend(2.5f32.to_le_bytes());
        assert_eq!(text(&d, 256, false, &data), "Intel=-10.9degC Motorola=-2 Speed=2.5m/s");
        // A short frame has only the signals that fit.
        assert_eq!(text(&d, 256, false, &data[..2]), "Intel=-10.9degC");
        assert_eq!(text(&d, 1, true, &[0, 0xFF, 0]), "Page=0 First=Minus");
        assert_eq!(text(&d, 1, true, &[1, 0xFF, 1]), "Page=1 Second=1022");
        assert!(d.message_of(1, false).is_none());
        assert_eq!(d.message_of(256, false).unwrap().signals[0].comment, "two\nSG_ lines, \"quoted\"");
    }

    #[test]
    fn refuses() {
        for bad in ["", "hello", "BO_ x M: 8 A", "BO_ 1 M: 8 A\n SG_ s : 0|65@1+ (1,0) [0|0] \"\" A", "CM_ \"open"] {
            assert!(Dbc::parse("t", bad.as_bytes()).is_err(), "{bad}");
        }
        // Latin-1.
        let mut f = b"BO_ 1 M: 8 A\n SG_ s : 0|8@1+ (1,0) [0|0] \"".to_vec();
        f.extend(b"\xB0C\" A\n");
        assert_eq!(text(&Dbc::parse("t", &f).unwrap(), 1, false, &[7]), "s=7°C");
    }
}
