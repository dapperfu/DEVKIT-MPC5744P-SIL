//! The board on e200-rs, without anything of the operating system: the window
//! (machine.rs) and the web page (docs/wasm) both run this.

use e200_debug::Firmware;
use sim_board::Bench;
use sim_kernel::SimTime;
use sim_mcu::control::{
    BootMode, CanFrame, DeviceConfig, Fidelity, Flaw, LedState, Limits, SimConfig, SimControl, SimState, StopReason,
};
use sim_nets::{Drive, Logic};

/// Quarter turns clockwise of the photograph when the window opens: upright,
/// with RV1 and D7 at the top.
pub const START_ROTATION: u8 = 3;

/// Center of D7 on the photograph, as a fraction of the image width and height.
/// The RGB LED sits on the right half of the board, between the potentiometer
/// and the user switches.
pub const D7_X: f32 = 623.0 / 746.0;
pub const D7_Y: f32 = 187.0 / 405.0;
/// Half the width and height of the picture of D7 (`d7_image`), as fractions of
/// the photograph. Its three discs cover the round lens, 15 px across.
pub const D7_HALF: (f32, f32) = (10.5 / 746.0, 10.5 / 405.0);
/// Pixels along each side of the picture of D7.
pub const D7_PIXELS: usize = 96;
/// Red, green and blue of D7. All three added together are white.
const D7_COLORS: [[u8; 3]; 3] = [[220, 30, 30], [30, 200, 50], [40, 80, 230]];

/// The colour of D7 at a point, in photograph pixels from its center, y down:
/// discs with red at the top, green at the lower left and blue at the lower
/// right. Light adds up where lit discs overlap. Discs that are off tint the photograph.
fn d7_color(on: [bool; 3], x: f32, y: f32) -> [u8; 4] {
    const RADIUS: f32 = 6.5;
    const OFFSET: f32 = 3.9;
    const DIRECTIONS: [(f32, f32); 3] = [(0.0, -1.0), (-0.866, 0.5), (0.866, 0.5)];
    let covers = DIRECTIONS.map(|(dx, dy)| (x - dx * OFFSET).hypot(y - dy * OFFSET) <= RADIUS);
    let add = |use_disc: [bool; 3]| {
        let mut sum = [0u8; 3];
        for (color, _) in D7_COLORS.iter().zip(use_disc).filter(|(_, used)| *used) {
            for (s, c) in sum.iter_mut().zip(color) {
                *s = s.saturating_add(*c);
            }
        }
        sum
    };
    let lit = [0, 1, 2].map(|i| covers[i] && on[i]);
    let (color, alpha) = if lit.contains(&true) {
        (add(lit), 255)
    } else if covers.contains(&true) {
        (add(covers), 40)
    } else {
        ([0; 3], 0)
    };
    [color[0], color[1], color[2], alpha]
}

/// D7 as `D7_PIXELS` squared RGBA pixels, alpha not multiplied in, smooth at the edges.
pub fn d7_image(on: [bool; 3]) -> Vec<u8> {
    const SUB: usize = 4;
    let half = D7_HALF.0 * 746.0;
    let at = |i: usize| (i as f32 + 0.5) / (D7_PIXELS * SUB) as f32 * 2.0 * half - half;
    let mut image = Vec::with_capacity(D7_PIXELS * D7_PIXELS * 4);
    for py in 0..D7_PIXELS {
        for px in 0..D7_PIXELS {
            let mut sum = [0u32; 4];
            for s in 0..SUB * SUB {
                let [r, g, b, a] = d7_color(on, at(px * SUB + s % SUB), at(py * SUB + s / SUB)).map(u32::from);
                for (t, v) in sum.iter_mut().zip([r * a, g * a, b * a, a]) {
                    *t += v;
                }
            }
            let a = sum[3];
            image.extend([sum[0], sum[1], sum[2]].map(|v| (v / a.max(1)) as u8));
            image.push((a / (SUB * SUB) as u32) as u8);
        }
    }
    image
}

/// Which picture of D7 to show, of the eight in the order of `d7_states`.
pub fn d7_index(on: [bool; 3]) -> usize {
    usize::from(on[0]) | usize::from(on[1]) << 1 | usize::from(on[2]) << 2
}

/// Every combination of red, green and blue.
pub fn d7_states() -> [[bool; 3]; 8] {
    std::array::from_fn(|i| [i & 1 != 0, i & 2 != 0, i & 4 != 0])
}

/// LEDs plugged into header J1 (Rev E), as in the Blink5 example: anode on
/// J1-04..J1-12, cathode on J1-16 (PB6). Each entry is the pad's net, the
/// pin, the pad's center on the photograph (fractions of width and height)
/// and the LED colour. J1 is the 2x8 header at the top middle; the even pins
/// run along its top row, J1-02 on the right and J1-16 on the left, 15.7 px
/// apart on the 746 px photograph, so the LEDs sit one per pad, side by side.
pub const J1_LEDS: [(&str, &str, f32, f32, [u8; 3]); 5] = [
    ("PA4", "J1-04", 430.3 / 746.0, 41.0 / 405.0, [220, 30, 30]),
    ("PA5", "J1-06", 414.6 / 746.0, 41.0 / 405.0, [255, 140, 0]),
    ("PA6", "J1-08", 398.9 / 746.0, 41.0 / 405.0, [240, 210, 0]),
    ("PA7", "J1-10", 383.2 / 746.0, 41.0 / 405.0, [30, 200, 50]),
    ("PA8", "J1-12", 367.5 / 746.0, 41.0 / 405.0, [40, 90, 230]),
];
/// The common return of the J1 LEDs, J1-16.
pub const J1_RETURN: &str = "PB6";

/// Name of the board in e200-rs, and of the one device on it.
pub const BOARD: &str = "DEVKIT-MPC5744P";
pub const DEVICE: &str = "dut";
/// Name of the inputs driven from the window.
pub const SOURCE: &str = "gui";
/// Voltage at the top of RV1 with jumper J19 as delivered.
pub const RV1_MICROVOLTS: i64 = 3_300_000;
/// Full travel of RV1.
pub const RV1_MAX: i64 = 4095;
/// First addresses of ADC_0 to ADC_3, which e200-rs takes as the names of the
/// modules. What it refuses in them does not end the run: the connectors of
/// the board are open here, and a channel without a voltage would. It reads 0.
const ADCS: [u32; 4] = [0xFBE0_0000, 0xFFE0_4000, 0xFBE0_8000, 0xFFE0_C000];
/// CAN frames taken at once.
const BATCH: usize = 16_384;
/// Frames that e200-rs keeps until they are taken.
const KEEP: usize = 1 << 16;

/// What the window draws: D7, then the J1 LED pads and their return.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Lights {
    /// Red, green, blue.
    pub d7: [bool; 3],
    pub j1: [bool; 5],
    pub j1_return_low: bool,
}

pub const D7: [&str; 3] = ["LED_RED", "LED_GREEN", "LED_BLUE"];

/// An input as a level at its pad. A released switch leaves the pad to its pull-down.
pub fn input(part: &str, value: u32) -> Option<(&str, Drive)> {
    let name = part.strip_prefix("part:")?;
    let drive = match name {
        "SW1" | "SW2" if value != 0 => Drive::strong(true),
        "SW1" | "SW2" => Drive::Released,
        "RV1" => Drive::analog(i64::from(value).min(RV1_MAX) * RV1_MICROVOLTS / RV1_MAX),
        _ => return None,
    };
    Some((name, drive))
}

pub fn ended(reason: Option<&StopReason>) -> String {
    match reason {
        Some(StopReason::Unsupported { message }) => format!("stopped, e200-rs has no model for this: {message}"),
        Some(StopReason::Internal { message }) => format!("stopped, fault in the simulator: {message}"),
        Some(StopReason::ResourceLimit { message }) => format!("stopped: {message}"),
        Some(other) => format!("stopped: {other:?}"),
        None => "stopped".into(),
    }
}

/// The simulated chip and board, with a program loaded.
pub struct Chip {
    pub sim: Bench,
    /// Name of the board's CAN bus.
    pub network: String,
    cursor: u64,
    unmodeled_told: bool,
}

impl Chip {
    /// Loads an ELF file as the boot ROM would start it.
    pub fn new(elf: &[u8]) -> Result<Self, String> {
        let firmware = Firmware::parse(elf).map_err(|e| e.to_string())?;
        let board = sim_board::board(BOARD).map_err(|e| e.to_string())?;
        let device = sim_mcu::definition::mpc5744p()
            .map_err(|e| e.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))?;
        let mut sim = Bench::new(SimConfig {
            devices: vec![DeviceConfig {
                name: DEVICE.into(),
                device: board.file.device.clone(),
                revision: device.silicon.revision.clone(),
                package: Some(board.file.package.clone()),
                board: Some(format!("{}-rev-{}", board.file.name, board.file.revision)),
                jumpers: vec![],
                watchdog: true,
                crystals: vec![],
                environment: vec![],
                lockstep: Default::default(),
            }],
            // Closer to the chip than `functional`, and faster: fewer
            // instructions run in the same virtual time.
            fidelity: Fidelity::InstructionTimed,
            // Strict mode refuses the memory writes of a debugger.
            strict: false,
            allow_unmodeled: ADCS.map(|a| (a, a)).to_vec(),
            limits: Limits { captured_edges: KEEP, ..Limits::default() },
        })
        .map_err(|e| e.to_string())?;
        sim.load(DEVICE, &firmware.image, BootMode::BootHeader).map_err(|e| e.to_string())?;
        Ok(Self {
            sim,
            network: format!("{DEVICE}.CAN0"),
            cursor: 0,
            unmodeled_told: false,
        })
    }

    pub fn now(&self) -> SimTime {
        self.sim.now()
    }

    /// Runs to `until`. An error if the simulation has ended before.
    pub fn run(&mut self, until: SimTime) -> Result<(), String> {
        if matches!(self.sim.state(), SimState::Error | SimState::Completed) {
            return Err(ended(self.sim.stop_reason()));
        }
        match self.sim.run_until(until).map_err(|e| e.to_string())? {
            StopReason::TimeReached => Ok(()),
            other => Err(ended(Some(&other))),
        }
    }

    /// `part:SW1` 0/1, `part:RV1` 0..4095.
    pub fn drive(&mut self, part: &str, value: u32) -> Result<(), String> {
        let Some((name, drive)) = input(part, value) else {
            return Ok(());
        };
        self.sim.drive(SOURCE, &format!("{DEVICE}.{name}"), drive, None).map_err(|e| e.to_string())
    }

    pub fn lights(&self) -> Result<Lights, String> {
        let see = |name: &str| self.sim.observe(&format!("{DEVICE}.{name}")).map_err(|e| e.to_string());
        let mut l = Lights::default();
        for (on, name) in l.d7.iter_mut().zip(D7) {
            *on = see(name)?.led == Some(LedState::On);
        }
        for (high, led) in l.j1.iter_mut().zip(J1_LEDS) {
            *high = see(led.0)?.logic == Logic::High;
        }
        l.j1_return_low = see(J1_RETURN)?.logic == Logic::Low;
        Ok(l)
    }

    /// The frames on the board's CAN bus since the last call.
    pub fn frames(&mut self) -> Result<Vec<CanFrame>, String> {
        let b = self.sim.can_frames(&self.network, self.cursor, BATCH).map_err(|e| e.to_string())?;
        self.cursor = b.next;
        Ok(b.frames)
    }

    /// True once, when an ADC has done what e200-rs has no result for.
    pub fn unmodeled(&mut self) -> bool {
        let first = !self.unmodeled_told && self.sim.flaws().contains(&Flaw::NoModel);
        self.unmodeled_told |= first;
        first
    }
}

/// Only the ADCs get this far, see `ADCS`.
pub const UNMODELED: &str = "an ADC converts a channel with nothing connected, which reads 0, or uses a function without a model";

/// A frame as a `candump -l` log line, `(1.234567) can0 123#1122`, stamped
/// with virtual time.
pub fn candump_log(f: &CanFrame) -> String {
    let us = f.time.0 / 1_000_000;
    let id = if f.extended { format!("{:08X}", f.id) } else { format!("{:03X}", f.id) };
    let data: String = f.data.iter().map(|b| format!("{b:02X}")).collect();
    let body = match (f.fd, f.remote) {
        (true, _) => format!("#{:X}{data}", u8::from(f.brs) | u8::from(f.esi) << 1),
        (_, true) => format!("R{:X}", f.data.len()),
        _ => data,
    };
    format!("({}.{:06}) can0 {id}#{body}", us / 1_000_000, us % 1_000_000)
}

/// Turns a `candump -l` log line, `(1697535023.000000) can0 123#1122`, into
/// the line `candump -ta can0` prints, `(1697535023.000000)  can0  123   [2]  11 22`.
pub fn candump_display(log: &str) -> Option<String> {
    let mut parts = log.split_whitespace();
    let stamp = parts.next()?;
    let iface = parts.next()?;
    let frame = parts.next()?;
    let (id, rest) = frame.split_once('#')?;
    let id = format!("{id:>3}");
    let id = if id.len() > 3 { format!("{id:>8}") } else { id };
    if let Some(fd) = rest.strip_prefix('#') {
        let data = fd.get(1..).unwrap_or("");
        let bytes = hex_bytes(data)?;
        return Some(format!(
            "{stamp}  {iface}  {id}  [{:02}]  {}",
            bytes.len(),
            bytes.join(" ")
        ));
    }
    if let Some(dlc) = rest.strip_prefix('R') {
        let dlc = dlc.chars().next().and_then(|c| c.to_digit(16)).unwrap_or(0);
        return Some(format!("{stamp}  {iface}  {id}   [{dlc}]  remote request"));
    }
    let bytes = hex_bytes(rest)?;
    Some(format!(
        "{stamp}  {iface}  {id}   [{}]  {}",
        bytes.len(),
        bytes.join(" ")
    ))
}

fn hex_bytes(data: &str) -> Option<Vec<String>> {
    let data: String = data.chars().filter(|c| *c != '.').collect();
    if data.len() % 2 != 0 || !data.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(
        data.as_bytes()
            .chunks(2)
            .map(|c| String::from_utf8_lossy(c).to_uppercase())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn can(id: u32, extended: bool, remote: bool, fd: bool, data: &[u8]) -> CanFrame {
        CanFrame {
            time: SimTime(1_234_567_000_000),
            id,
            extended,
            remote,
            fd,
            brs: fd,
            esi: false,
            data: data.to_vec(),
            source: String::new(),
        }
    }

    #[test]
    fn log_lines() {
        assert_eq!(candump_log(&can(0x12, false, false, false, &[0x11, 0xAB])), "(1.234567) can0 012#11AB");
        assert_eq!(candump_log(&can(0x12, true, false, false, &[])), "(1.234567) can0 00000012#");
        assert_eq!(candump_log(&can(0x7FF, false, true, false, &[0; 4])), "(1.234567) can0 7FF#R4");
        assert_eq!(candump_log(&can(0x100, false, false, true, &[0xAA])), "(1.234567) can0 100##1AA");
    }

    #[test]
    fn inputs() {
        assert_eq!(input("part:RV1", 4095), Some(("RV1", Drive::analog(3_300_000))));
        assert_eq!(input("part:RV1", 0), Some(("RV1", Drive::analog(0))));
        assert_eq!(input("part:SW1", 1), Some(("SW1", Drive::strong(true))));
        assert_eq!(input("part:SW2", 0), Some(("SW2", Drive::Released)));
        assert_eq!(input("net:PA0", 1), None);
    }

    /// The program converts RV1, on channel 6 of ADC_1. Here it converts
    /// channel 0, which is PB13, an open pin of J4.
    #[test]
    fn an_open_adc_channel_does_not_end_the_run() {
        // se_bseti r3, 25 or 31, then e_stw r3, NCMR0.
        const CHANNEL_6: [u8; 6] = [0x65, 0x93, 0x54, 0x64, 0x40, 0xA4];
        const CHANNEL_0: [u8; 6] = [0x65, 0xF3, 0x54, 0x64, 0x40, 0xA4];
        let until = SimTime(200_000_000_000);
        let mut elf = include_bytes!("../docs/wasm/programs/Buttons_Pot_CAN_MPC5744P.elf").to_vec();

        let mut chip = Chip::new(&elf).unwrap();
        chip.drive("part:RV1", 0).unwrap();
        chip.run(until).unwrap();
        assert!(!chip.unmodeled());

        let found: Vec<usize> = (0..elf.len()).filter(|&i| elf[i..].starts_with(&CHANNEL_6)).collect();
        let [at] = found[..] else { panic!("the program selects its channel at {found:?}") };
        elf[at..at + 6].copy_from_slice(&CHANNEL_0);
        let mut chip = Chip::new(&elf).unwrap();
        chip.run(until).unwrap();
        // The user is told, once.
        assert!(chip.unmodeled());
        assert!(!chip.unmodeled());
    }

    #[test]
    fn d7_mixes_light() {
        let all = [true; 3];
        assert_eq!(d7_color(all, 0.0, 0.0), [255, 255, 255, 255]);
        // Each disc alone, then each pair, away from the third disc.
        assert_eq!(d7_color(all, 0.0, -8.0), [220, 30, 30, 255]);
        assert_eq!(d7_color(all, -7.0, 4.0), [30, 200, 50, 255]);
        assert_eq!(d7_color(all, 7.0, 4.0), [40, 80, 230, 255]);
        assert_eq!(d7_color(all, -4.5, -2.6), [250, 230, 80, 255]);
        assert_eq!(d7_color(all, 4.5, -2.6), [255, 110, 255, 255]);
        assert_eq!(d7_color(all, 0.0, 5.2), [70, 255, 255, 255]);
        // A disc that is off adds nothing to one that is on.
        assert_eq!(d7_color([true, false, false], 0.0, 0.0), [220, 30, 30, 255]);
        assert_eq!(d7_color([false; 3], 0.0, 0.0)[3], 40);
        // The lens is covered all the way round.
        for i in 0..360 {
            let (s, c) = (i as f32).to_radians().sin_cos();
            assert_eq!(d7_color(all, 7.4 * c, 7.4 * s)[3], 255);
        }
        for (i, on) in d7_states().into_iter().enumerate() {
            assert_eq!(d7_index(on), i);
            assert_eq!(d7_image(on).len(), D7_PIXELS * D7_PIXELS * 4);
        }
    }

    #[test]
    fn candump_lines() {
        assert_eq!(
            candump_display("(1697535023.000000) can0 123#1122334455667788").as_deref(),
            Some("(1697535023.000000)  can0  123   [8]  11 22 33 44 55 66 77 88")
        );
        assert_eq!(
            candump_display("(1.000000) can0 12345678#").as_deref(),
            Some("(1.000000)  can0  12345678   [0]  ")
        );
        assert_eq!(
            candump_display("(1.000000) can0 7FF#R").as_deref(),
            Some("(1.000000)  can0  7FF   [0]  remote request")
        );
        assert_eq!(
            candump_display("(1.000000) can0 100##1aabb").as_deref(),
            Some("(1.000000)  can0  100  [02]  AA BB")
        );
    }
}
