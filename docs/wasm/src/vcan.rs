//! `vcan0`, a CAN bus that exists only in this page: the board's CAN0 is on
//! it, and so is the page, which can send frames and shows all of them.
//! e200-rs carries the frames, with the bit timing that the firmware set.

use std::collections::{BTreeMap, VecDeque};

use sim_kernel::SimTime;
use sim_mcu::control::{CanFrame, SimControl};

use crate::chip::{candump_display, candump_log, Chip};
use crate::dbc::Dbc;

/// Lines kept before the oldest go.
const LINES: usize = 5000;
/// Frames kept for a listener that does not take them.
const WAITING: usize = 8192;
/// Name of the page on the bus. e200-rs wants outside names to start like this.
const PAGE: &str = "external.page";

/// A frame that the page sends again and again.
pub struct Repeat {
    pub text: String,
    pub period_ms: u32,
    frame: CanFrame,
    next: SimTime,
}

#[derive(Default)]
pub struct Vcan {
    /// All frames, each also in the `candump -ta` format.
    pub log: Vec<(String, CanFrame)>,
    /// The latest frame of each identifier, extended or not.
    pub latest: BTreeMap<(u32, bool), CanFrame>,
    /// What the frames mean.
    pub dbc: Option<Dbc>,
    /// Frames of the board for the XCP client, once it listens.
    inbox: Option<VecDeque<CanFrame>>,
    /// Frames since the start, by sender.
    pub from_board: u64,
    pub from_page: u64,
    pub repeats: Vec<Repeat>,
}

/// A classical frame in the notation of `cansend`: `123#11.22`, `00000123#`, `123#R4`.
pub fn parse(text: &str) -> Result<CanFrame, String> {
    let (id, data) = text.trim().split_once('#').ok_or("write a frame as ID#DATA, such as 123#1122")?;
    let extended = match id.len() {
        3 => false,
        8 => true,
        _ => return Err("the ID has 3 hexadecimal digits, or 8 for an extended one".into()),
    };
    let limit = if extended { 0x1FFF_FFFF } else { 0x7FF };
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    let id = Some(id).filter(|s| hex(s)).and_then(|s| u32::from_str_radix(s, 16).ok());
    let id = id.filter(|i| *i <= limit).ok_or(format!("the ID is hexadecimal, up to {limit:X}"))?;
    let (remote, data) = match data.strip_prefix(['R', 'r']) {
        Some("") => (true, vec![]),
        Some(n) => {
            let n: usize = n.parse().ok().filter(|n| *n <= 8).ok_or("a remote frame is ID#R0 to ID#R8")?;
            (true, vec![0; n])
        }
        None => {
            let digits: String = data.chars().filter(|c| *c != '.' && *c != ' ').collect();
            if !hex(&digits) || digits.len() % 2 != 0 || digits.len() > 16 {
                return Err("the data is up to 8 bytes of two hexadecimal digits".into());
            }
            let byte = |i| u8::from_str_radix(&digits[i..i + 2], 16).unwrap_or(0);
            (false, (0..digits.len()).step_by(2).map(byte).collect())
        }
    };
    Ok(CanFrame { remote, ..data_frame(id, extended, data) })
}

/// A classical data frame from the page.
pub fn data_frame(id: u32, extended: bool, data: Vec<u8>) -> CanFrame {
    CanFrame {
        time: SimTime::ZERO,
        id,
        extended,
        remote: false,
        fd: false,
        brs: false,
        esi: false,
        data,
        source: PAGE.into(),
    }
}

fn put(chip: &mut Chip, frame: &CanFrame, at: SimTime) -> Result<(), String> {
    let network = chip.network.clone();
    let frame = CanFrame { time: at, ..frame.clone() };
    chip.sim.can_send(&network, frame).map_err(|e| format!("vcan0: {e}"))
}

impl Vcan {
    /// Sends one frame now. It is on the bus as soon as the simulation runs.
    pub fn send(&mut self, chip: &mut Chip, frame: &CanFrame) -> Result<(), String> {
        put(chip, frame, chip.now())
    }

    /// Sends a frame every `period_ms` of virtual time from now on.
    pub fn repeat(&mut self, text: &str, period_ms: u32, now: SimTime) -> Result<(), String> {
        self.repeats.push(Repeat {
            frame: parse(text)?,
            text: text.trim().into(),
            period_ms: period_ms.max(1),
            next: now,
        });
        Ok(())
    }

    /// Puts the repeated frames due before `until` on the bus.
    pub fn schedule(&mut self, chip: &mut Chip, until: SimTime) -> Result<(), String> {
        for r in &mut self.repeats {
            while r.next < until {
                put(chip, &r.frame, r.next.max(chip.now()))?;
                r.next = SimTime(r.next.0 + u64::from(r.period_ms) * 1_000_000_000);
            }
        }
        Ok(())
    }

    /// Takes the frames that have passed over the bus.
    pub fn collect(&mut self, chip: &mut Chip) -> Result<(), String> {
        for f in chip.frames()? {
            let own = f.source == PAGE;
            *(if own { &mut self.from_page } else { &mut self.from_board }) += 1;
            let line = candump_display(&candump_log(&f).replacen(" can0 ", " vcan0 ", 1)).unwrap_or_default();
            if self.log.len() >= LINES {
                self.log.drain(..LINES / 10);
            }
            let line = if own { format!("{line}   (page)") } else { line };
            if let Some(inbox) = self.inbox.as_mut().filter(|i| !own && i.len() < WAITING) {
                inbox.push_back(f.clone());
            }
            if !f.remote {
                self.latest.insert((f.id, f.extended), f.clone());
            }
            self.log.push((line, f));
        }
        Ok(())
    }

    /// Keeps the frames of the board from now on for [`Self::received`].
    pub fn listen(&mut self) {
        self.inbox = Some(VecDeque::new());
    }

    pub fn received(&mut self) -> Option<CanFrame> {
        self.inbox.as_mut()?.pop_front()
    }

    /// What a frame says, by the DBC: `NAME: Signal=1 V, …`.
    pub fn meaning(&self, f: &CanFrame) -> Option<String> {
        let m = self.dbc.as_ref()?.message_of(f.id, f.extended)?;
        let values = if f.remote { vec![] } else { m.decode(&f.data) };
        let values: Vec<_> = values
            .iter()
            .map(|(s, v)| if s.unit.is_empty() { format!("{}={v}", s.name) } else { format!("{}={v} {}", s.name, s.unit) })
            .collect();
        Some(if values.is_empty() { m.name.clone() } else { format!("{}: {}", m.name, values.join(", ")) })
    }

    /// Virtual time starts again: the repeated frames too.
    pub fn restart(&mut self) {
        self.log.clear();
        self.latest.clear();
        self.inbox = None;
        (self.from_board, self.from_page) = (0, 0);
        for r in &mut self.repeats {
            r.next = SimTime::ZERO;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cansend_notation() {
        let f = parse(" 123#DE.ad.00 ").unwrap();
        assert_eq!((f.id, f.extended, f.remote, f.data), (0x123, false, false, vec![0xDE, 0xAD, 0]));
        let f = parse("00000123#").unwrap();
        assert_eq!((f.id, f.extended, f.data.len()), (0x123, true, 0));
        let f = parse("7FF#R8").unwrap();
        assert_eq!((f.remote, f.data.len()), (true, 8));
        for bad in ["", "123", "12#00", "800#00", "FFFFFFFF#", "+12#00", "123#0", "123#zz", "123#é1", "123#001122334455667788", "123#R9"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
