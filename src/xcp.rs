//! Calibration tracking. An XCP master on the board's CAN bus (xcp-client,
//! CANape, pyxcp) reads calibrations with UPLOAD and changes them with
//! DOWNLOAD. Watching those frames, with the A2L to name the addresses,
//! gives each calibration's value as read and every change to it.

use std::collections::HashMap;
use std::path::Path;

use crate::dbc::{Frame, EXT_FLAG};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Dtype {
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    F32,
    F64,
}

impl Dtype {
    fn parse(s: &str) -> Option<Dtype> {
        Some(match s {
            "UBYTE" => Dtype::U8,
            "SBYTE" => Dtype::I8,
            "UWORD" => Dtype::U16,
            "SWORD" => Dtype::I16,
            "ULONG" => Dtype::U32,
            "SLONG" => Dtype::I32,
            "FLOAT32_IEEE" => Dtype::F32,
            "FLOAT64_IEEE" => Dtype::F64,
            _ => return None,
        })
    }

    fn size(self) -> u32 {
        match self {
            Dtype::U8 | Dtype::I8 => 1,
            Dtype::U16 | Dtype::I16 => 2,
            Dtype::U32 | Dtype::I32 | Dtype::F32 => 4,
            Dtype::F64 => 8,
        }
    }

    fn decode(self, b: &[u8], big: bool) -> f64 {
        let mut a = [0u8; 8];
        let n = b.len();
        a[..n].copy_from_slice(b);
        if big {
            a[..n].reverse();
        }
        let u = u64::from_le_bytes(a);
        match self {
            Dtype::U8 => u as u8 as f64,
            Dtype::I8 => u as u8 as i8 as f64,
            Dtype::U16 => u as u16 as f64,
            Dtype::I16 => u as u16 as i16 as f64,
            Dtype::U32 => u as u32 as f64,
            Dtype::I32 => u as u32 as i32 as f64,
            Dtype::F32 => f64::from(f32::from_bits(u as u32)),
            Dtype::F64 => f64::from_bits(u),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Characteristic {
    pub name: String,
    pub address: u32,
    pub dtype: Dtype,
    pub unit: String,
    /// physical = raw * factor + offset
    pub factor: f64,
    pub offset: f64,
}

#[derive(Default, Debug)]
pub struct A2l {
    pub chars: Vec<Characteristic>,
    pub big_endian: bool,
}

/// Splits A2L text into words, keeping "quoted strings" whole and
/// dropping /* */ and // comments.
fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' => {
                let mut s = String::new();
                while let Some(c) = it.next() {
                    match c {
                        '\\' => s.extend(it.next()),
                        '"' => break,
                        c => s.push(c),
                    }
                }
                out.push(format!("\"{s}"));
            }
            '/' if it.peek() == Some(&'*') => {
                let mut prev = ' ';
                for c in it.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    prev = c;
                }
            }
            '/' if it.peek() == Some(&'/') => {
                for c in it.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            c if c.is_whitespace() => {}
            c => {
                let mut s = String::from(c);
                while let Some(&n) = it.peek() {
                    if n.is_whitespace() || n == '"' {
                        break;
                    }
                    s.push(n);
                    it.next();
                }
                out.push(s);
            }
        }
    }
    out
}

fn num(s: &str) -> Option<f64> {
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok().map(|v| v as f64)
    } else {
        s.parse().ok()
    }
}

impl A2l {
    pub fn load(path: &Path) -> Result<A2l, String> {
        let text = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(A2l::parse(&String::from_utf8_lossy(&text)))
    }

    /// Reads scalar CHARACTERISTICs (VALUE), their RECORD_LAYOUT data type
    /// and COMPU_METHOD (IDENTICAL, LINEAR, linear RAT_FUNC), and BYTE_ORDER.
    pub fn parse(text: &str) -> A2l {
        let t = tokens(text);
        let mut layouts: HashMap<&str, Dtype> = HashMap::new();
        let mut compu: HashMap<&str, (f64, f64, String)> = HashMap::new();
        let mut raw = Vec::new();
        let mut big = true;
        let mut i = 0;
        while i < t.len() {
            match t[i].as_str() {
                "BYTE_ORDER" if i + 1 < t.len() => big = t[i + 1] != "MSB_LAST",
                "/begin" if i + 1 < t.len() => {
                    let end = t[i..].iter().position(|w| w == "/end").map_or(t.len(), |p| i + p).max(i + 2);
                    let body = &t[i + 2..end];
                    match t[i + 1].as_str() {
                        "RECORD_LAYOUT" => {
                            if let Some(p) = body.iter().position(|w| w == "FNC_VALUES") {
                                if let (Some(name), Some(dt)) =
                                    (body.first(), body.get(p + 2).and_then(|d| Dtype::parse(d)))
                                {
                                    layouts.insert(name, dt);
                                }
                            }
                        }
                        "COMPU_METHOD" if body.len() >= 5 => {
                            let unit = body[4].trim_start_matches('"').to_string();
                            let (mut f, mut o) = (1.0, 0.0);
                            if let Some(p) = body.iter().position(|w| w == "COEFFS_LINEAR") {
                                f = body.get(p + 1).and_then(|s| num(s)).unwrap_or(1.0);
                                o = body.get(p + 2).and_then(|s| num(s)).unwrap_or(0.0);
                            } else if let Some(p) = body.iter().position(|w| w == "COEFFS") {
                                // int = (b*phys + c) / f, so phys = (f*int - c) / b.
                                let c: Vec<f64> =
                                    body[p + 1..].iter().take(6).filter_map(|s| num(s)).collect();
                                if c.len() == 6 && c[0] == 0.0 && c[3] == 0.0 && c[4] == 0.0 && c[1] != 0.0 {
                                    f = c[5] / c[1];
                                    o = -c[2] / c[1];
                                }
                            }
                            compu.insert(&body[0], (f, o, unit));
                        }
                        "CHARACTERISTIC" if body.len() >= 6 && body[2] == "VALUE" => {
                            if let Some(addr) = num(&body[3]) {
                                raw.push((body[0].clone(), addr as u32, body[4].clone(), body[6.min(body.len() - 1)].clone()));
                            }
                        }
                        _ => {}
                    }
                    // Nested /begin blocks are walked into, not skipped.
                    i += 2;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        let chars = raw
            .into_iter()
            .filter_map(|(name, address, layout, conv)| {
                let dtype = *layouts.get(layout.as_str())?;
                let (factor, offset, unit) = compu.get(conv.as_str()).cloned().unwrap_or((1.0, 0.0, String::new()));
                Some(Characteristic { name, address, dtype, unit, factor, offset })
            })
            .collect();
        A2l { chars, big_endian: big }
    }
}

/// A calibration value seen on the bus.
#[derive(Clone, Debug)]
pub struct CalEvent {
    /// Virtual time in ns, filled in by the caller.
    pub t: u64,
    pub name: String,
    pub address: u32,
    pub value: f64,
    pub unit: String,
    /// A DOWNLOAD (change) rather than an UPLOAD (read).
    pub write: bool,
}

/// Follows one XCP master/slave pair on CAN.
pub struct Snoop {
    pub a2l: A2l,
    cmd_id: u32,
    res_id: u32,
    big: bool,
    /// Target memory as far as it has been read or written.
    mem: HashMap<u32, u8>,
    mta: u32,
    /// The last command, until its response arrives.
    last_cmd: u8,
    /// UPLOAD data still to arrive: (address, bytes left).
    upload: Option<(u32, u32)>,
    /// DOWNLOAD data waiting for the positive response.
    staged: Vec<(u32, Vec<u8>)>,
    /// Last reported value per calibration.
    last: HashMap<String, f64>,
}

impl Snoop {
    pub fn new(a2l: A2l, cmd_id: u32, res_id: u32) -> Snoop {
        let big = a2l.big_endian;
        Snoop {
            a2l,
            cmd_id,
            res_id,
            big,
            mem: HashMap::new(),
            mta: 0,
            last_cmd: 0,
            upload: None,
            staged: Vec::new(),
            last: HashMap::new(),
        }
    }

    fn addr(&self, b: &[u8]) -> u32 {
        let a = [b[0], b[1], b[2], b[3]];
        if self.big { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) }
    }

    pub fn feed(&mut self, f: &Frame) -> Vec<CalEvent> {
        let id = f.id & !EXT_FLAG;
        let d = &f.data;
        if d.is_empty() {
            return Vec::new();
        }
        if id == self.cmd_id {
            self.command(d);
            Vec::new()
        } else if id == self.res_id {
            self.response(d)
        } else {
            Vec::new()
        }
    }

    fn command(&mut self, d: &[u8]) {
        let pid = d[0];
        self.last_cmd = pid;
        match pid {
            // SET_MTA: res res ext addr
            0xF6 if d.len() >= 8 => self.mta = self.addr(&d[4..8]),
            // UPLOAD n
            0xF5 if d.len() >= 2 => {
                self.upload = Some((self.mta, u32::from(d[1])));
                self.mta += u32::from(d[1]);
            }
            // SHORT_UPLOAD n res ext addr
            0xF4 if d.len() >= 8 => {
                let a = self.addr(&d[4..8]);
                self.upload = Some((a, u32::from(d[1])));
                self.mta = a + u32::from(d[1]);
            }
            // DOWNLOAD n data.., DOWNLOAD_NEXT n data..
            0xF0 | 0xEF if d.len() >= 2 => {
                let n = (usize::from(d[1])).min(d.len() - 2);
                self.staged.push((self.mta, d[2..2 + n].to_vec()));
                self.mta += n as u32;
            }
            // DOWNLOAD_MAX data..
            0xF1 => {
                self.staged.push((self.mta, d[1..].to_vec()));
                self.mta += (d.len() - 1) as u32;
            }
            // SHORT_DOWNLOAD n res ext addr data..
            0xED if d.len() >= 8 => {
                let a = self.addr(&d[4..8]);
                let n = usize::from(d[1]).min(d.len() - 8);
                self.staged.push((a, d[8..8 + n].to_vec()));
                self.mta = a + n as u32;
            }
            _ => {}
        }
    }

    fn response(&mut self, d: &[u8]) -> Vec<CalEvent> {
        match d[0] {
            0xFF => {}
            0xFE => {
                // Error: nothing was written, nothing comes back.
                self.staged.clear();
                self.upload = None;
                return Vec::new();
            }
            // Events, service requests and DAQ lists.
            _ => return Vec::new(),
        }
        let mut events = Vec::new();
        if self.last_cmd == 0xFF && d.len() >= 3 {
            // CONNECT: COMM_MODE_BASIC bit 0 is the byte order (1 = Motorola).
            self.big = d[2] & 1 == 1;
        }
        if let Some((addr, left)) = self.upload {
            let data = &d[1..d.len().min(1 + left as usize)];
            self.store(addr, data);
            events.extend(self.decode(addr, data.len() as u32, false));
            let left = left - data.len() as u32;
            self.upload = (left > 0).then_some((addr + data.len() as u32, left));
        }
        for (addr, data) in std::mem::take(&mut self.staged) {
            self.store(addr, &data);
            events.extend(self.decode(addr, data.len() as u32, true));
        }
        events
    }

    fn store(&mut self, addr: u32, data: &[u8]) {
        for (i, b) in data.iter().enumerate() {
            self.mem.insert(addr + i as u32, *b);
        }
    }

    /// The calibrations touching [addr, addr+n) whose bytes are all known.
    /// Reads are reported once and again when the value has moved; every
    /// write is reported.
    fn decode(&mut self, addr: u32, n: u32, write: bool) -> Vec<CalEvent> {
        let mut out = Vec::new();
        for c in &self.a2l.chars {
            let size = c.dtype.size();
            if c.address >= addr + n || c.address + size <= addr {
                continue;
            }
            let bytes: Option<Vec<u8>> = (0..size).map(|i| self.mem.get(&(c.address + i)).copied()).collect();
            let Some(bytes) = bytes else { continue };
            let value = c.dtype.decode(&bytes, self.big) * c.factor + c.offset;
            let prev = self.last.insert(c.name.clone(), value);
            if write || prev != Some(value) {
                out.push(CalEvent {
                    t: 0,
                    name: c.name.clone(),
                    address: c.address,
                    value,
                    unit: c.unit.clone(),
                    write,
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A2L: &str = r#"
    /begin MOD_COMMON "" BYTE_ORDER MSB_FIRST /end MOD_COMMON
    /begin RECORD_LAYOUT RL_UBYTE FNC_VALUES 1 UBYTE ROW_DIR DIRECT /end RECORD_LAYOUT
    /begin RECORD_LAYOUT RL_UWORD FNC_VALUES 1 UWORD ROW_DIR DIRECT /end RECORD_LAYOUT
    /begin COMPU_METHOD CM_rpm "" LINEAR "%6.1" "rpm" COEFFS_LINEAR 0.5 10 /end COMPU_METHOD
    /begin CHARACTERISTIC led_red_enable "x" VALUE 0x40000014 RL_UBYTE 0 NO_COMPU_METHOD 0 255 /end CHARACTERISTIC
    /begin CHARACTERISTIC idle "y" VALUE 0x40000020 RL_UWORD 0 CM_rpm 0 65535 /end CHARACTERISTIC
    "#;

    fn frame(id: u32, data: &[u8]) -> Frame {
        Frame { t: 0.0, id, data: data.to_vec() }
    }

    #[test]
    fn parses_a2l() {
        let a = A2l::parse(A2L);
        assert!(a.big_endian);
        assert_eq!(a.chars.len(), 2);
        assert_eq!(a.chars[1].factor, 0.5);
        assert_eq!(a.chars[1].unit, "rpm");
    }

    #[test]
    fn read_then_change() {
        let mut s = Snoop::new(A2l::parse(A2L), 0x7E0, 0x7E1);
        // SHORT_UPLOAD 1 byte at 0x40000014 -> 1
        s.feed(&frame(0x7E0, &[0xF4, 1, 0, 0, 0x40, 0, 0, 0x14]));
        let e = s.feed(&frame(0x7E1, &[0xFF, 1]));
        assert_eq!((e.len(), e[0].value, e[0].write), (1, 1.0, false));
        // Same value read again: nothing new.
        s.feed(&frame(0x7E0, &[0xF4, 1, 0, 0, 0x40, 0, 0, 0x14]));
        assert!(s.feed(&frame(0x7E1, &[0xFF, 1])).is_empty());
        // SET_MTA + DOWNLOAD 0
        s.feed(&frame(0x7E0, &[0xF6, 0, 0, 0, 0x40, 0, 0, 0x14]));
        s.feed(&frame(0x7E1, &[0xFF]));
        s.feed(&frame(0x7E0, &[0xF0, 1, 0]));
        let e = s.feed(&frame(0x7E1, &[0xFF]));
        assert_eq!((e[0].value, e[0].write), (0.0, true));
        // Word with a conversion: raw 0x0100 -> 256*0.5+10
        s.feed(&frame(0x7E0, &[0xF6, 0, 0, 0, 0x40, 0, 0, 0x20]));
        s.feed(&frame(0x7E1, &[0xFF]));
        s.feed(&frame(0x7E0, &[0xF0, 2, 1, 0]));
        let e = s.feed(&frame(0x7E1, &[0xFF]));
        assert_eq!(e[0].value, 138.0);
    }
}
