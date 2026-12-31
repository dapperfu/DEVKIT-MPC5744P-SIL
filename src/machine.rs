//! The simulated board: e200-rs in this process, or an `e200-sim serve` that
//! already runs. The harness thread in main.rs advances either in 1 ms quanta.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

use e200_debug::gdb::{GdbStub, Status, DEFAULT_SLICE};
use e200_debug::Firmware;
use serde_json::{json, Value};
use sim_board::Bench;
use sim_kernel::SimTime;
use sim_mcu::control::{
    BootMode, CanFrame, DeviceConfig, Fidelity, Flaw, LedState, Limits, SimConfig, SimControl, SimState, StopReason,
};
use sim_native::can::CanBridge;
use sim_native::{listen_tcp, Adapter, Exposure};
use sim_nets::{Drive, Logic};

use crate::hostcan;
use crate::link::{Endpoint, Stream};

/// Name of the board in e200-rs, and of the one device on it.
const BOARD: &str = "DEVKIT-MPC5744P";
const DEVICE: &str = "dut";
/// Name of the inputs driven from the window.
const SOURCE: &str = "gui";
/// Voltage at the top of RV1 with jumper J19 as delivered.
const RV1_MICROVOLTS: i64 = 3_300_000;
/// Full travel of RV1.
const RV1_MAX: i64 = 4095;
/// How long a stopped debugger is listened to before the window gets a turn.
const IDLE: Duration = Duration::from_millis(20);
const PS_PER_NS: u64 = 1000;
/// CAN frames taken at once; the most `e200-sim serve` gives in one reply.
const BATCH: usize = 16_384;

/// What the window draws: D7, then the J1 LED pads and their return.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Lights {
    /// Red, green, blue.
    pub d7: [bool; 3],
    pub j1: [bool; 5],
    pub j1_return_low: bool,
}

const D7: [&str; 3] = ["LED_RED", "LED_GREEN", "LED_BLUE"];

pub trait Machine {
    /// Virtual time in ns.
    fn now(&self) -> u64;
    /// Advances to `until` (ns). False if it is not there yet because a
    /// debugger holds the target; an error if the simulation has ended.
    fn run(&mut self, until: u64) -> Result<bool, String>;
    /// Called while the window holds the simulation: answers a debugger.
    fn idle(&mut self) -> Result<(), String>;
    /// `part:SW1` 0/1, `part:RV1` 0..4095.
    fn drive(&mut self, part: &str, value: u32) -> Result<(), String>;
    fn lights(&mut self) -> Result<Lights, String>;
    /// The CAN frames since the last call.
    fn frames(&mut self) -> Result<Vec<CanFrame>, String>;
    /// Something the user should know, once.
    fn note(&mut self) -> Option<String>;
}

/// An input as a level at its pad. A released switch leaves the pad to its pull-down.
fn input(part: &str, value: u32) -> Option<(&str, Drive)> {
    let name = part.strip_prefix("part:")?;
    let drive = match name {
        "SW1" | "SW2" if value != 0 => Drive::strong(true),
        "SW1" | "SW2" => Drive::Released,
        "RV1" => Drive::analog(i64::from(value).min(RV1_MAX) * RV1_MICROVOLTS / RV1_MAX),
        _ => return None,
    };
    Some((name, drive))
}

fn ended(reason: Option<&StopReason>) -> String {
    match reason {
        Some(StopReason::Unsupported { message }) => format!("stopped, e200-rs has no model for this: {message}"),
        Some(StopReason::Internal { message }) => format!("stopped, fault in the simulator: {message}"),
        Some(StopReason::ResourceLimit { message }) => format!("stopped: {message}"),
        Some(other) => format!("stopped: {other:?}"),
        None => "stopped".into(),
    }
}

/// e200-rs in this process.
pub struct Local {
    sim: Bench,
    can: Option<CanBridge<hostcan::Port>>,
    /// Bridge problems at which the next note is due.
    can_due: u64,
    cursor: u64,
    network: String,
    gdb: Option<TcpListener>,
    debugger: Option<(TcpStream, GdbStub)>,
    unmodeled_told: bool,
}

impl Local {
    /// Loads the ELF as the boot ROM would start it. A debugger can connect
    /// to `gdb` on 127.0.0.1 at any time.
    pub fn new(elf: &Path, can: Option<hostcan::Port>, gdb: Option<u16>) -> Result<Self, String> {
        let named = |e: &dyn std::fmt::Display| format!("{}: {e}", elf.display());
        let bytes = std::fs::read(elf).map_err(|e| named(&e))?;
        let firmware = Firmware::parse(&bytes).map_err(|e| named(&e))?;
        let board = sim_board::board(BOARD).map_err(|e| e.to_string())?;
        let device = sim_mcu::definition::mpc5744p().map_err(|e| format!("MPC5744P: {}", e.len()))?;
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
            }],
            // Closer to the chip than `functional`, and faster: fewer
            // instructions run in the same virtual time.
            fidelity: Fidelity::InstructionTimed,
            // Strict mode refuses the memory writes of a debugger.
            strict: false,
            allow_unmodeled: vec![],
            limits: Limits::default(),
        })
        .map_err(|e| e.to_string())?;
        sim.load(DEVICE, &firmware.image, BootMode::BootHeader).map_err(|e| named(&e))?;
        let gdb = gdb
            .map(|port| {
                let l = listen_tcp(("127.0.0.1", port), Exposure::Loopback)?;
                l.set_nonblocking(true)?;
                Ok(l)
            })
            .transpose()
            .map_err(|e: std::io::Error| format!("GDB server on port {}: {e}", gdb.unwrap_or(0)))?;
        let network = format!("{DEVICE}.CAN0");
        Ok(Self {
            sim,
            can: can.map(|port| CanBridge::new(port, &network, None)),
            can_due: 1,
            cursor: 0,
            network,
            gdb,
            debugger: None,
            unmodeled_told: false,
        })
    }

    /// Takes a waiting debugger. It finds the target stopped.
    fn accept(&mut self) -> Result<(), String> {
        let (Some(listener), None) = (&self.gdb, &self.debugger) else {
            return Ok(());
        };
        let Ok((stream, _)) = listener.accept() else {
            return Ok(());
        };
        let set = stream
            .set_nonblocking(false)
            .and_then(|()| stream.set_nodelay(true))
            .and_then(|()| stream.set_read_timeout(Some(IDLE)))
            .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(5))));
        if set.is_ok() {
            let stub = GdbStub::new(&self.sim, DEVICE).map_err(|e| e.to_string())?;
            self.debugger = Some((stream, stub));
        }
        Ok(())
    }

    /// One exchange with the debugger. With `until` a running target also
    /// runs one slice, at most to there.
    fn attend(&mut self, until: Option<SimTime>) -> Result<(), String> {
        let Some((stream, stub)) = &mut self.debugger else {
            return Ok(());
        };
        let running = stub.status() == Status::Running;
        let mut buffer = [0; 4096];
        // Wait for a stopped target's next command, but not for a running one's.
        let read = stream.set_nonblocking(running && until.is_some()).and_then(|()| stream.read(&mut buffer));
        let n = match read {
            Ok(0) => None,
            Ok(n) => Some(n),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => Some(0),
            Err(_) => None,
        };
        let mut alive = n.is_some();
        if let Some(n) = n {
            let mut out = stub.receive(&mut self.sim, &buffer[..n]);
            if let Some(until) = until {
                stub.slice = SimTime(until.0.saturating_sub(self.sim.now().0).clamp(1, DEFAULT_SLICE.0));
                out.extend(stub.poll(&mut self.sim));
            }
            alive = stream.set_nonblocking(false).and_then(|()| stream.write_all(&out)).is_ok();
        }
        let status = stub.status();
        if !alive || matches!(status, Status::Detached | Status::Killed) {
            stub.release(&mut self.sim);
            self.debugger = None;
        }
        if status == Status::Killed {
            return Err("ended by the debugger".into());
        }
        Ok(())
    }
}

impl Machine for Local {
    fn now(&self) -> u64 {
        self.sim.now().0 / PS_PER_NS
    }

    fn run(&mut self, until: u64) -> Result<bool, String> {
        if let Some(can) = &mut self.can {
            can.pump(&mut self.sim);
        }
        let until = SimTime(until * PS_PER_NS);
        self.accept()?;
        while self.debugger.is_some() && self.sim.now() < until {
            self.attend(Some(until))?;
            if self.debugger.as_ref().is_some_and(|d| d.1.status() == Status::Stopped) {
                return Ok(false);
            }
        }
        if self.sim.now() >= until {
            return Ok(true);
        }
        if matches!(self.sim.state(), SimState::Error | SimState::Completed) {
            return Err(ended(self.sim.stop_reason()));
        }
        match self.sim.run_until(until).map_err(|e| e.to_string())? {
            StopReason::TimeReached => Ok(true),
            other => Err(ended(Some(&other))),
        }
    }

    fn idle(&mut self) -> Result<(), String> {
        self.accept()?;
        self.attend(None)
    }

    fn drive(&mut self, part: &str, value: u32) -> Result<(), String> {
        let Some((name, drive)) = input(part, value) else {
            return Ok(());
        };
        self.sim.drive(SOURCE, &format!("{DEVICE}.{name}"), drive, None).map_err(|e| e.to_string())
    }

    fn lights(&mut self) -> Result<Lights, String> {
        let see = |name: &str| self.sim.observe(&format!("{DEVICE}.{name}")).map_err(|e| e.to_string());
        let mut l = Lights::default();
        for (on, name) in l.d7.iter_mut().zip(D7) {
            *on = see(name)?.led == Some(LedState::On);
        }
        for (high, led) in l.j1.iter_mut().zip(crate::J1_LEDS) {
            *high = see(led.0)?.logic == Logic::High;
        }
        l.j1_return_low = see(crate::J1_RETURN)?.logic == Logic::Low;
        Ok(l)
    }

    fn frames(&mut self) -> Result<Vec<CanFrame>, String> {
        let b = self.sim.can_frames(&self.network, self.cursor, BATCH).map_err(|e| e.to_string())?;
        self.cursor = b.next;
        Ok(b.frames)
    }

    fn note(&mut self) -> Option<String> {
        if let Some(can) = &self.can {
            let s = can.stats();
            let problems = s.dropped_in + s.dropped_out + s.errors;
            if problems >= self.can_due {
                // Doubles, so that a dead interface does not fill the status line.
                self.can_due = problems * 2;
                return Some(format!(
                    "CAN: {problems} frames or reads failed, last: {}",
                    s.last_error.as_deref().unwrap_or("frames came too fast")
                ));
            }
        }
        if !self.unmodeled_told && self.sim.flaws().contains(&Flaw::NoModel) {
            self.unmodeled_told = true;
            return Some("the program uses a part of the chip that e200-rs does not model".into());
        }
        None
    }
}

/// `e200-sim serve`, over its SIL protocol version 1 (docs/protocol.md in e200-rs).
pub struct Remote {
    reader: BufReader<Stream>,
    writer: Stream,
    id: u64,
    device: String,
    /// ps
    now: u64,
    cursor: String,
}

impl Remote {
    pub fn attach(at: &Endpoint, quit: &dyn Fn() -> bool) -> Result<Self, String> {
        at.check()?;
        let writer = at.connect(quit)?;
        let reader = BufReader::new(writer.try_clone().map_err(|e| e.to_string())?);
        let mut r = Self {
            reader,
            writer,
            id: 0,
            device: String::new(),
            now: 0,
            cursor: "0".into(),
        };
        r.ask("HELLO", json!({"versions": [1]}))?;
        let about = r.ask("DESCRIBE", json!({}))?;
        let device = &about["config"]["devices"][0];
        let board = device["board"].as_str().unwrap_or("no board");
        if !board.starts_with(BOARD) {
            return Err(format!("{at} simulates {board}, not {BOARD}"));
        }
        r.device = device["name"].as_str().unwrap_or(DEVICE).to_string();
        let ready = r.ask("READY", json!({}))?;
        r.now = time(&ready)?;
        Ok(r)
    }

    fn ask(&mut self, op: &str, params: Value) -> Result<Value, String> {
        self.id += 1;
        let id = self.id.to_string();
        let mut line = json!({"v": 1, "id": id, "op": op, "params": params}).to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).map_err(|e| format!("e200-sim: {e}"))?;
        line.clear();
        if self.reader.read_line(&mut line).map_err(|e| format!("e200-sim: {e}"))? == 0 {
            return Err("e200-sim closed the connection".into());
        }
        let mut reply: Value = serde_json::from_str(&line).map_err(|e| format!("e200-sim: {e}"))?;
        if reply["ok"] == true {
            return Ok(reply["result"].take());
        }
        let error = &reply["error"];
        Err(format!(
            "e200-sim: {op}: {} ({})",
            error["message"].as_str().unwrap_or(&line),
            error["code"].as_str().unwrap_or("error")
        ))
    }
}

/// Times and counts are decimal strings in the protocol.
fn time(v: &Value) -> Result<u64, String> {
    v["time"].as_str().and_then(|t| t.parse().ok()).ok_or_else(|| format!("e200-sim: no time in {v}"))
}

fn frame(v: &Value) -> Option<CanFrame> {
    let is = |name: &str| v[name].as_bool().unwrap_or(false);
    let hex = v["data"].as_str()?;
    let data = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(CanFrame {
        time: SimTime(time(v).ok()?),
        id: u32::try_from(v["id"].as_u64()?).ok()?,
        extended: is("extended"),
        remote: is("remote"),
        fd: is("fd"),
        brs: is("brs"),
        esi: is("esi"),
        data,
        source: v["source"].as_str().unwrap_or_default().into(),
    })
}

impl Machine for Remote {
    fn now(&self) -> u64 {
        self.now / PS_PER_NS
    }

    fn run(&mut self, until: u64) -> Result<bool, String> {
        let r = self.ask("RUN_UNTIL", json!({"until": (until * PS_PER_NS).to_string()}))?;
        self.now = time(&r)?;
        match r["stop"]["reason"].as_str() {
            Some("time_reached") => Ok(true),
            reason => Err(format!(
                "stopped: {} {}",
                reason.unwrap_or("no reason given"),
                r["stop"]["message"].as_str().unwrap_or_default()
            )),
        }
    }

    fn idle(&mut self) -> Result<(), String> {
        std::thread::sleep(IDLE);
        Ok(())
    }

    fn drive(&mut self, part: &str, value: u32) -> Result<(), String> {
        let Some((name, drive)) = input(part, value) else {
            return Ok(());
        };
        let endpoint = format!("{}.{name}", self.device);
        match drive {
            Drive::Released => self.ask("RELEASE", json!({"source": SOURCE, "endpoint": endpoint})),
            Drive::Active { level: sim_nets::Level::Analog(uv), .. } => self.ask(
                "DRIVE",
                json!({"source": SOURCE, "endpoint": endpoint, "drive": {"state": "analog", "microvolts": uv.to_string()}}),
            ),
            Drive::Active { .. } => {
                self.ask("DRIVE", json!({"source": SOURCE, "endpoint": endpoint, "drive": {"state": "high"}}))
            }
        }
        .map(|_| ())
    }

    fn lights(&mut self) -> Result<Lights, String> {
        let names = D7.into_iter().chain(crate::J1_LEDS.iter().map(|l| l.0)).chain([crate::J1_RETURN]);
        let endpoints: Vec<String> = names.map(|n| format!("{}.{n}", self.device)).collect();
        let r = self.ask("OBSERVE", json!({"endpoints": endpoints}))?;
        let seen = &r["observations"];
        let mut l = Lights::default();
        for (i, on) in l.d7.iter_mut().enumerate() {
            *on = seen[i]["led"] == "on";
        }
        for (i, high) in l.j1.iter_mut().enumerate() {
            *high = seen[D7.len() + i]["state"] == "high";
        }
        l.j1_return_low = seen[D7.len() + l.j1.len()]["state"] == "low";
        Ok(l)
    }

    fn frames(&mut self) -> Result<Vec<CanFrame>, String> {
        let network = format!("{}.CAN0", self.device);
        let r = self.ask("CAN_RECEIVE", json!({"network": network, "cursor": self.cursor}))?;
        if let Some(next) = r["next"].as_str() {
            self.cursor = next.into();
        }
        Ok(r["frames"].as_array().into_iter().flatten().filter_map(frame).collect())
    }

    fn note(&mut self) -> Option<String> {
        None
    }
}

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

    /// The demo's three tasks each light their colour at once, then blink it.
    #[test]
    fn hello_world_blinks() {
        let Some(elf) = crate::tests::demo() else { return };
        let mut m = Local::new(&elf, None, None).unwrap();
        m.drive("part:RV1", 2048).unwrap();
        m.drive("part:SW1", 1).unwrap();
        assert_eq!(m.lights().unwrap().d7, [false; 3]);
        let mut seen = Vec::new();
        for ms in 1..=3100 {
            assert!(m.run(ms * 1_000_000).unwrap());
            assert_eq!(m.now(), ms * 1_000_000);
            let now = m.lights().unwrap().d7;
            if seen.last().map(|s: &(u64, [bool; 3])| s.1) != Some(now) {
                seen.push((ms, now));
            }
        }
        assert!(seen.iter().any(|(ms, d7)| *ms < 100 && *d7 == [true; 3]), "{seen:?}");
        assert!(seen.len() > 3, "{seen:?}");
    }

    #[test]
    fn frames_of_the_protocol() {
        let v = json!({"time": "5000", "id": 288, "data": "0a0B", "source": "dut.CAN_0"});
        let f = frame(&v).unwrap();
        assert_eq!((f.time, f.id, f.data), (SimTime(5000), 288, vec![0x0A, 0x0B]));
        assert!(frame(&json!({"time": "5000", "id": 288, "data": "zz"})).is_none());
    }
}
