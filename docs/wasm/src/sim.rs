//! The simulation behind the page: the board, its inputs and `vcan0`.

use sim_kernel::SimTime;

use crate::chip::{Chip, Lights, UNMODELED};
use crate::vcan::{data_frame, parse, Vcan};

/// Virtual time between two looks at the host clock: short enough that a slow
/// program does not hold up the page.
const SLICE: SimTime = SimTime(200_000_000);
/// One press of Step.
const STEP: u64 = 1_000_000_000;

/// A program in the page.
pub struct Program {
    pub name: &'static str,
    pub elf: &'static [u8],
    /// Its CAN database, with the file name.
    pub dbc: Option<(&'static str, &'static [u8])>,
    pub about: &'static str,
}

macro_rules! file {
    ($name:literal) => {
        include_bytes!(concat!("../programs/", $name))
    };
}

pub const PROGRAMS: [Program; 6] = [
    Program {
        name: "Hello_World_FreeRTOS",
        elf: file!("Hello_World_FreeRTOS.elf"),
        dbc: None,
        about: "Three tasks blink the colours of D7. No CAN",
    },
    Program {
        name: "Blink5",
        elf: file!("Blink5.elf"),
        dbc: None,
        about: "Five LEDs on header J1. XCP: 15 calibrations set which blink, how fast and how long",
    },
    Program {
        name: "Buttons_Pot_CAN",
        elf: file!("Buttons_Pot_CAN_MPC5744P.elf"),
        dbc: Some(("Buttons_Pot_CAN_MPC5744P.dbc", file!("Buttons_Pot_CAN_MPC5744P.dbc"))),
        about: "SW1 and SW2 switch blue and red, RV1 dims green, a CAN frame reports them. DBC, XCP measurements",
    },
    Program {
        name: "Turn_Signal",
        elf: file!("Turn_Signal_MPC5744P.elf"),
        dbc: Some(("Turn_Signal_MPC5744P.dbc", file!("Turn_Signal_MPC5744P.dbc"))),
        about: "SW1 and SW2 are the stalk of a turn signal, RV1 sets its rate. DBC, XCP calibrations",
    },
    Program {
        name: "Fault_Manager",
        elf: file!("Fault_Manager_MPC5744P.elf"),
        dbc: Some(("Fault_Manager_MPC5744P.dbc", file!("Fault_Manager_MPC5744P.dbc"))),
        about: "RV1 is a sensor with limits, SW2 breaks its line, SW1 clears the faults. DBC, XCP calibrations",
    },
    Program {
        name: "HeartBeatCAN",
        elf: file!("HeartBeatCAN.elf"),
        dbc: Some(("HeartBeatCAN.dbc", file!("HeartBeatCAN.dbc"))),
        about: "Four counters on CAN at 1, 2, 10 and 20 Hz. DBC",
    },
];

pub struct Machine {
    pub name: String,
    elf: Vec<u8>,
    chip: Option<Chip>,
    pub running: bool,
    pub status: String,
    pub lights: Lights,
    pub switches: [bool; 2],
    pub pot: u32,
    pub vcan: Vcan,
    /// Virtual time that the host clock is ahead, in ps.
    debt: u64,
    /// Virtual time that already ran while the XCP client waited, in ps.
    ahead: u64,
}

impl Machine {
    pub fn new() -> Self {
        let mut m = Self {
            name: String::new(),
            elf: Vec::new(),
            chip: None,
            running: false,
            status: String::new(),
            lights: Lights::default(),
            switches: [false; 2],
            pot: 2048,
            vcan: Vcan::default(),
            debt: 0,
            ahead: 0,
        };
        m.load(PROGRAMS[0].name, PROGRAMS[0].elf.to_vec());
        m
    }

    /// Loads a program and runs it from reset.
    pub fn load(&mut self, name: &str, elf: Vec<u8>) {
        self.name = name.into();
        self.elf = elf;
        self.running = true;
        self.reset();
    }

    /// Power-on reset. The inputs stay as they are, and so do the frames
    /// that the page repeats.
    pub fn reset(&mut self) {
        self.vcan.restart();
        self.lights = Lights::default();
        self.debt = 0;
        self.ahead = 0;
        self.chip = None;
        match Chip::new(&self.elf) {
            Ok(chip) => {
                self.chip = Some(chip);
                self.status = if self.running { "running" } else { "stopped" }.into();
                for i in 0..2 {
                    self.set_switch(i, self.switches[i]);
                }
                self.set_pot(self.pot);
            }
            Err(e) => {
                self.running = false;
                self.status = format!("{}: {e}", self.name);
            }
        }
    }

    pub fn loaded(&self) -> bool {
        self.chip.is_some()
    }

    /// Virtual time in ps.
    pub fn now(&self) -> SimTime {
        self.chip.as_ref().map_or(SimTime::ZERO, Chip::now)
    }

    /// Does something with the board, and stops at an error.
    fn with(&mut self, f: impl FnOnce(&mut Chip, &mut Vcan) -> Result<(), String>) -> bool {
        let Some(chip) = &mut self.chip else {
            return false;
        };
        let done = f(chip, &mut self.vcan);
        if let Err(e) = &done {
            self.running = false;
            self.status = e.clone();
        }
        done.is_ok()
    }

    pub fn set_switch(&mut self, i: usize, on: bool) {
        self.switches[i] = on;
        self.with(|c, _| c.drive(&format!("part:SW{}", i + 1), u32::from(on)));
    }

    pub fn set_pot(&mut self, value: u32) {
        self.pot = value;
        self.with(|c, _| c.drive("part:RV1", value));
    }

    /// Sends one frame from the page.
    pub fn send(&mut self, text: &str) -> Result<(), String> {
        match &mut self.chip {
            Some(chip) => self.vcan.send(chip, &parse(text)?),
            None => Err("no program is loaded".into()),
        }
    }

    /// Sends the frame of a program in the page.
    pub fn send_data(&mut self, id: u32, extended: bool, data: &[u8]) -> Result<(), String> {
        self.moving()?;
        match &mut self.chip {
            Some(chip) => self.vcan.send(chip, &data_frame(id, extended, data.to_vec())),
            None => Err("no program is loaded".into()),
        }
    }

    fn moving(&self) -> Result<(), String> {
        if self.running { Ok(()) } else { Err("the simulation is stopped".into()) }
    }

    /// Runs on for a program in the page that waits for a frame. The time is
    /// taken off the next [`Self::tick`].
    pub fn run_ahead(&mut self) -> Result<(), String> {
        self.moving()?;
        self.ahead += SLICE.0;
        let until = SimTime(self.now().0 + SLICE.0);
        if self.advance(until) { Ok(()) } else { Err(self.status.clone()) }
    }

    fn advance(&mut self, until: SimTime) -> bool {
        self.with(|c, v| {
            v.schedule(c, until)?;
            c.run(until)?;
            v.collect(c)
        })
    }

    fn look(&mut self) {
        let Some(chip) = &mut self.chip else { return };
        if let Ok(l) = chip.lights() {
            self.lights = l;
        }
        if chip.unmodeled() {
            self.status = UNMODELED.into();
        }
    }

    pub fn step(&mut self) {
        self.advance(SimTime(self.now().0 + STEP));
        self.look();
    }

    /// Runs for `wall` seconds of host time at `speed` times real time, or as
    /// far as it gets with None, until `expired` says that the page needs its turn.
    pub fn tick(&mut self, wall: f64, speed: Option<f64>, expired: impl Fn() -> bool) {
        if !self.running {
            self.debt = 0;
            self.ahead = 0;
            return;
        }
        let start = self.now().0;
        let end = match speed {
            Some(s) => {
                let due = self.debt + (wall * s * 1e12) as u64;
                let done = due.min(self.ahead);
                self.ahead -= done;
                start + due - done
            }
            None => u64::MAX,
        };
        while self.now().0 + SLICE.0 <= end {
            if !self.advance(SimTime(self.now().0 + SLICE.0)) {
                break;
            }
            if expired() {
                break;
            }
        }
        // What is left is made up for later, unless the host is too slow for it.
        self.debt = if speed.is_some() { (end - self.now().0).min(SLICE.0) } else { 0 };
        self.look();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(m: &mut Machine, ms: u64) {
        let end = m.now().0 + ms * STEP;
        while m.now().0 < end {
            m.step();
            assert!(m.loaded() && m.status == "running", "{}", m.status);
        }
    }

    #[test]
    fn every_program_runs() {
        let mut m = Machine::new();
        for p in PROGRAMS {
            m.load(p.name, p.elf.to_vec());
            run(&mut m, 100);
        }
    }

    #[test]
    fn hello_world_lights_d7() {
        let mut m = Machine::new();
        run(&mut m, 100);
        assert_eq!(m.lights.d7, [true; 3]);
    }

    #[test]
    fn blink5_lights_j1() {
        let mut m = Machine::new();
        m.load(PROGRAMS[1].name, PROGRAMS[1].elf.to_vec());
        let mut seen = [false; 5];
        for _ in 0..1000 {
            m.step();
            for (s, on) in seen.iter_mut().zip(m.lights.j1) {
                *s |= on && m.lights.j1_return_low;
            }
        }
        assert_eq!(seen, [true; 5]);
    }

    #[test]
    fn the_page_and_the_board_talk_on_vcan0() {
        let mut m = Machine::new();
        m.load(PROGRAMS[2].name, PROGRAMS[2].elf.to_vec());
        m.set_pot(4095);
        run(&mut m, 150);
        let last = |m: &Machine, id: &str| m.vcan.log.iter().rev().find(|l| l.0.contains(id)).map(|l| l.0.clone()).unwrap_or_default();
        assert!(last(&m, "  120  ").ends_with("00 0F FF FF"), "{:?}", m.vcan.log);
        m.set_switch(0, true);
        run(&mut m, 50);
        assert!(last(&m, "  120  ").ends_with("05 0F FF FF"), "{}", last(&m, "  120  "));
        // XCP CONNECT, and the answer of the firmware.
        m.send("7E0#FF00").unwrap();
        run(&mut m, 50);
        assert!(last(&m, "  7E0  ").ends_with("FF 00   (page)"));
        assert!(last(&m, "  7E1  ").contains("[8]  FF"), "{:?}", m.vcan.log);
        // A repeated frame keeps its period in virtual time, also after a reset.
        m.vcan.repeat("321#01", 20, m.now()).unwrap();
        for _ in 0..2 {
            let before = m.vcan.from_page;
            run(&mut m, 200);
            assert_eq!(m.vcan.from_page - before, 10);
            m.reset();
        }
        assert!(m.send("nonsense").is_err());
    }

    #[test]
    fn a_wrong_file_is_refused_and_the_next_one_runs() {
        let mut m = Machine::new();
        m.load("x.elf", b"not an elf".to_vec());
        assert!(!m.loaded() && !m.running && m.status.starts_with("x.elf: "), "{}", m.status);
        m.step();
        m.tick(1.0, Some(1.0), || false);
        m.load(PROGRAMS[0].name, PROGRAMS[0].elf.to_vec());
        run(&mut m, 5);
    }

    #[test]
    fn the_databases_match_the_programs() {
        let mut m = Machine::new();
        for p in PROGRAMS {
            let Some((name, dbc)) = p.dbc else { continue };
            m.load(p.name, p.elf.to_vec());
            m.vcan.dbc = Some(crate::dbc::Dbc::parse(name, dbc).unwrap());
            m.set_switch(0, true);
            run(&mut m, 1100);
            m.set_switch(0, false);
            assert!(!m.vcan.log.is_empty(), "{} is silent", p.name);
            for (line, f) in &m.vcan.log {
                assert!(m.vcan.meaning(f).is_some_and(|t| t.contains('=')), "{}: {line}", p.name);
            }
        }
        m.load(PROGRAMS[2].name, PROGRAMS[2].elf.to_vec());
        m.vcan.dbc = PROGRAMS[2].dbc.map(|(n, d)| crate::dbc::Dbc::parse(n, d).unwrap());
        m.set_pot(4095);
        m.set_switch(0, true);
        run(&mut m, 100);
        let text = m.vcan.meaning(&m.vcan.latest[&(0x120, false)]).unwrap();
        assert!(text.contains("Button1=Pressed") && text.contains("Button2=Released") && text.contains("=4095"), "{text}");
    }

    #[test]
    fn pacing() {
        let mut m = Machine::new();
        for _ in 0..60 {
            m.tick(1.0 / 60.0, Some(2.0), || false);
        }
        let ms = m.now().0 / STEP;
        assert!((1999..=2000).contains(&ms), "{ms}");
        // A host that is too slow does not collect a debt.
        m.tick(100.0, Some(1.0), || true);
        assert!(m.now().0 / STEP <= ms + 1);
        m.running = false;
        let t = m.now();
        m.tick(1.0, None, || true);
        assert_eq!(m.now(), t);
        m.reset();
        assert_eq!((m.running, m.status.as_str()), (false, "stopped"));
    }
}
