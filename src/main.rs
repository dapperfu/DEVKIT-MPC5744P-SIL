//! DEVKIT-MPC5744P board window on the e200-rs simulator, which runs in this
//! process (machine.rs).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};


mod capture;
mod config;
mod dbc;
mod hostcan;
mod link;
mod machine;
mod plot;
mod record;
mod serve;
#[cfg(any(windows, test))]
mod socketcand;
#[cfg(windows)]
mod win;
mod xcp;
use config::{Config, Format};
use link::Endpoint;
use machine::{Lights, Local, Machine, Remote};
use record::{CalEvent, Recording, Sample};

const BOARD_JPEG: &[u8] = include_bytes!("../assets/devkit-mpc5744p.jpg");

/// Center of D7 on the photograph, as a fraction of the image width and height.
/// The RGB LED sits on the right half of the board, between the potentiometer
/// and the user switches.
const D7_X: f32 = 0.884;
const D7_Y: f32 = 0.501;

/// LEDs plugged into header J1 (Rev E), as in the Blink5 example: anode on
/// J1-04..J1-12, cathode on J1-16 (PB6). Each entry is the pad's net, the
/// pin, the pad's center on the photograph (fractions of width and height)
/// and the LED colour. J1 is the 2x8 header at the top middle; the even pins
/// run along its top row, J1-02 on the right and J1-16 on the left, 15.7 px
/// apart on the 746 px photograph, so the LEDs sit one per pad, side by side.
const J1_LEDS: [(&str, &str, f32, f32, [u8; 3]); 5] = [
    ("PA4", "J1-04", 430.3 / 746.0, 41.0 / 405.0, [220, 30, 30]),
    ("PA5", "J1-06", 414.6 / 746.0, 41.0 / 405.0, [255, 140, 0]),
    ("PA6", "J1-08", 398.9 / 746.0, 41.0 / 405.0, [240, 210, 0]),
    ("PA7", "J1-10", 383.2 / 746.0, 41.0 / 405.0, [30, 200, 50]),
    ("PA8", "J1-12", 367.5 / 746.0, 41.0 / 405.0, [40, 90, 230]),
];
/// The common return of the J1 LEDs, J1-16.
const J1_RETURN: &str = "PB6";

/// Lines the CAN window keeps before it drops the oldest.
const CAN_LINES: usize = 5000;

/// Virtual time between two SYNCs, in ns: the window acts on the board and
/// samples it only there.
const QUANTUM: u64 = 1_000_000;

/// Samples kept for the plot: 60 s at one per 1 ms SYNC.
const HIST: usize = 60_000;

/// Where the board's CAN bus is bridged on the host (see hostcan.rs).
/// `candump <iface>`, or `vcanctl dump <iface>` on Windows, then sees the
/// frames, and an XCP master on the same interface can calibrate the target.
#[derive(Clone, PartialEq, Eq, Debug)]
enum CanBind {
    Off,
    /// can0 if a real adapter is present, otherwise vcan0.
    Auto,
    Iface(String),
}

impl CanBind {
    fn parse(arg: &str) -> Self {
        match arg {
            "off" | "none" => CanBind::Off,
            "auto" => CanBind::Auto,
            iface => CanBind::Iface(iface.to_string()),
        }
    }

    /// The host interface to open, or why there is none.
    fn resolve(&self) -> Result<Option<String>, String> {
        match self {
            CanBind::Off => Ok(None),
            CanBind::Iface(name) => hostcan::check(name).map(|()| Some(name.clone())),
            CanBind::Auto => ["can0", "vcan0"]
                .into_iter()
                .find(|n| hostcan::check(n).is_ok())
                .map_or_else(|| hostcan::check("vcan0").map(|()| "vcan0"), Ok)
                .map(|n| Some(n.to_string())),
        }
    }
}

#[derive(Default)]
struct Board {
    red: bool,
    green: bool,
    blue: bool,
    /// J1 LED pads high, in J1_LEDS order, and PB6 driven low.
    j1: [bool; 5],
    j1_return_low: bool,
    status: String,
    /// What the CAN bus of the running board is bridged to, or why it is not.
    can_host: Option<Result<Option<String>, String>>,
    /// Virtual time of the last SYNC, in ns.
    t: u64,
    /// CAN frames in the `candump -ta` display format.
    can: Vec<String>,
    /// Frames not yet handed to the DBC decoder.
    frames: Vec<dbc::Frame>,
    /// Inputs as last driven, for the recorder.
    sw: [bool; 2],
    rv1: u16,
    /// Samples taken at each SYNC while recording.
    rec: Option<Recording>,
    /// The last HIST samples, for the plot.
    hist: VecDeque<Sample>,
    /// Calibration reads and changes seen this session.
    cal: Vec<CalEvent>,
    /// Virtual time over wall time, measured over the last half second.
    speedup: f64,
}

/// Run control for one simulation, shared by the window and the harness thread.
struct Ctrl {
    state: Mutex<CtrlState>,
    cv: Condvar,
    /// Inputs set in the window and not yet given to the board.
    drives: Mutex<Vec<(String, u32)>>,
}

struct CtrlState {
    running: bool,
    /// Quanta still to run while stopped.
    steps: u32,
    quit: bool,
    /// Multiple of real time; ignored when `max`.
    speed: f64,
    max: bool,
    /// Bumped when the speed changes, so pacing starts over.
    pace_gen: u64,
    /// Hold at the first SYNC at or after this virtual time (ns) until the
    /// window has captured it.
    hold_at: Option<u64>,
}

impl Ctrl {
    fn new() -> Self {
        Self {
            state: Mutex::new(CtrlState {
                running: true,
                steps: 0,
                quit: false,
                speed: 1.0,
                max: false,
                pace_gen: 0,
                hold_at: None,
            }),
            cv: Condvar::new(),
            drives: Mutex::new(Vec::new()),
        }
    }

    /// Drives a board part from the next quantum on: `part:SW1` 0/1,
    /// `part:RV1` 0..4095.
    fn drive(&self, id: &str, value: u32) {
        self.drives.lock().expect("drives lock").push((id.to_string(), value));
    }

    fn update(&self, f: impl FnOnce(&mut CtrlState)) {
        f(&mut self.state.lock().expect("ctrl lock"));
        self.cv.notify_all();
    }

    fn running(&self) -> bool {
        self.state.lock().expect("ctrl lock").running
    }

    /// Ends the session at the next quantum.
    fn shutdown(&self) {
        self.update(|s| s.quit = true);
    }

    fn quitting(&self) -> bool {
        self.state.lock().expect("ctrl lock").quit
    }

    /// (speed, max, pace_gen)
    fn pace(&self) -> (f64, bool, u64) {
        let s = self.state.lock().expect("ctrl lock");
        (s.speed, s.max, s.pace_gen)
    }

    /// Whether the board may run one more quantum from the SYNC at virtual
    /// time `t`. Waits a moment for it, unless `poll`.
    fn turn(&self, t: u64, poll: bool) -> Turn {
        let mut state = self.state.lock().expect("ctrl lock");
        for wait in [!poll, false] {
            if state.quit {
                return Turn::Quit;
            }
            let held = state.hold_at.is_some_and(|h| t >= h);
            if !held && state.running {
                return Turn::Go;
            }
            if !held && state.steps > 0 {
                state.steps -= 1;
                return Turn::Go;
            }
            if wait {
                state = self.cv.wait_timeout(state, Duration::from_millis(100)).expect("ctrl lock").0;
            }
        }
        Turn::Hold
    }

    /// Sleeps until `due`, or until the speed changes or the session ends.
    fn sleep_until(&self, due: Instant, pace_gen: u64) {
        let mut state = self.state.lock().expect("ctrl lock");
        while !state.quit && state.pace_gen == pace_gen {
            let Some(left) = due.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
                return;
            };
            state = self.cv.wait_timeout(state, left).expect("ctrl lock").0;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Turn {
    Go,
    Hold,
    Quit,
}

const USAGE: &str = "usage: devkit-mpc5744p-sil [CONFIG.toml | PROGRAM.elf]

Every setting (ELFs, CAN, speed, recording, plot, images, video) is in the
TOML file; see examples/ in the source tree. With no file, the
Hello_World_FreeRTOS demo runs on CAN auto; an ELF alone runs with the
default settings.";

/// Set on the processes started for the second and further ELFs: which
/// ELF of the config this process runs.
const BOARD_ENV: &str = "DEVKIT_SIL_BOARD";

/// An ELF given in place of a config runs with the default settings.
fn is_elf(p: &std::path::Path) -> bool {
    use std::io::Read;
    let mut m = [0u8; 4];
    std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut m)).is_ok() && m == *b"\x7fELF"
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    if args.len() > 1 || args.iter().any(|a| a.starts_with('-')) {
        eprintln!("{USAGE}");
        std::process::exit(2);
    }
    let path = args.first().map(PathBuf::from);
    let mut cfg = match &path {
        Some(p) if is_elf(p) => {
            let mut c = Config::default();
            c.sim.elf.push(std::path::absolute(p).unwrap_or_else(|_| p.clone()));
            c
        }
        Some(p) => Config::load(p).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(2);
        }),
        None => Config::default(),
    };
    if cfg.sim.elf.is_empty() {
        cfg.sim.elf.push(PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf"));
    }
    let n = cfg.sim.elf.len();
    if n > 1 && cfg.serve.is_some() {
        eprintln!("[serve] takes one ELF; run one bridge per ELF on its own address");
        std::process::exit(2);
    }
    // One board per ELF: each further ELF runs as its own process (own
    // window, own simulation) from the same config, told which ELF is its own.
    let mut children = Vec::new();
    let k = match std::env::var(BOARD_ENV).ok().and_then(|v| v.parse::<usize>().ok()) {
        Some(k) if k < n => k,
        _ => {
            if let (true, Some(p)) = (n > 1, &path) {
                let exe = std::env::current_exe().expect("current exe");
                for k in 1..n {
                    match Command::new(&exe).arg(p).env(BOARD_ENV, k.to_string()).spawn() {
                        Ok(c) => children.push(c),
                        Err(e) => eprintln!("{}: {e}", cfg.sim.elf[k].display()),
                    }
                }
            }
            0
        }
    };
    let peers: Vec<PathBuf> = cfg
        .sim
        .elf
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != k)
        .map(|(_, e)| e.clone())
        .collect();
    let cfg = cfg.for_board(k);
    let elf = cfg.sim.elf[0].clone();
    if let Some(serve) = &cfg.serve {
        let can = CanBind::parse(&cfg.sim.can);
        if let Err(e) = serve::serve(&serve.addr, elf, can) {
            eprintln!("[serve] {}: {e}", serve.addr);
            std::process::exit(1);
        }
        return Ok(());
    }
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1400.0, 820.0]),
        ..Default::default()
    };
    #[cfg(windows)]
    win::close_own_console();
    let title = format!(
        "devkit-sil: {}",
        elf.file_name().unwrap_or_default().to_string_lossy()
    );
    let result = eframe::run_native(
        &title,
        native,
        Box::new(|cc| Ok(Box::new(View::new(cc, cfg, peers)))),
    );
    for mut c in children {
        let _ = c.wait();
    }
    result
}

struct Session {
    board: Arc<Mutex<Board>>,
    ctrl: Arc<Ctrl>,
    thread: Option<thread::JoinHandle<()>>,
}

/// What a session simulates and what it is joined to.
struct Setup {
    elf: PathBuf,
    can: CanBind,
    gdb: Option<u16>,
    snoop: Option<xcp::Snoop>,
    /// `[sim] attach`: control this server instead of a simulation of our own.
    attach: Option<Endpoint>,
    /// Where RV1 stands at the start.
    rv1: u16,
}

impl Session {
    fn start(setup: Setup) -> Self {
        let status = match &setup.attach {
            Some(at) => format!("attaching to {at}"),
            None => format!("starting {}", setup.elf.display()),
        };
        let board = Arc::new(Mutex::new(Board {
            status,
            rv1: setup.rv1,
            ..Default::default()
        }));
        let ctrl = Arc::new(Ctrl::new());
        ctrl.drive("part:RV1", u32::from(setup.rv1));
        let (b, c) = (Arc::clone(&board), Arc::clone(&ctrl));
        let thread = Some(thread::spawn(move || simulate(b, c, setup)));
        Self { board, ctrl, thread }
    }

    /// A session with nothing behind it, for a window opened with the
    /// simulation stopped.
    fn stopped() -> Self {
        let ctrl = Arc::new(Ctrl::new());
        ctrl.shutdown();
        let board = Arc::new(Mutex::new(Board {
            status: "simulation stopped".into(),
            ..Default::default()
        }));
        Self { board, ctrl, thread: None }
    }

    /// Ends the simulation and waits for it, so that its GDB port and CAN
    /// interface are free for the next one.
    fn end(&mut self) {
        self.ctrl.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A video being captured: from the config, or started from the toolbar.
struct Clip {
    file: PathBuf,
    /// Virtual ns; `stop` is u64::MAX for a toolbar video until it is stopped.
    start: u64,
    stop: u64,
    fps: u32,
    /// Frames on virtual time (plays at 1x whatever the run speed), not wall time.
    scaled: bool,
    video: Option<capture::Video>,
    /// Virtual time of the next frame, for a scaled clip.
    next: u64,
    /// Wall clock at the first frame, for an unscaled clip.
    wall0: Option<Instant>,
    done: bool,
}

impl Clip {
    fn period(&self) -> u64 {
        1_000_000_000 / u64::from(self.fps.max(1))
    }
}

/// What a screenshot was taken for, carried through egui's screenshot event.
enum Shot {
    /// Scheduled images and video frames, at this virtual time.
    Sync(u64),
    /// The toolbar's screenshot button.
    Manual(PathBuf),
}

struct View {
    session: Session,
    pot: u32,
    sent_pot: Option<u32>,
    switches: [bool; 2],
    elf: PathBuf,
    can_bind: CanBind,
    /// Text of the custom interface field in Settings.
    can_custom: String,
    texture: egui::TextureHandle,
    show_can: bool,
    /// The CAN view floats in its own window instead of sitting under the board.
    can_popped: bool,
    /// Quarter turns clockwise of the board view, 0..4.
    rotation: u8,
    /// The loaded DBC; the CAN view shows its signals in a table.
    decoder: Option<dbc::Decoder>,
    /// Show the scrolling dump even with a DBC loaded.
    can_raw: bool,
    /// Highlight changed values in amber for a second.
    can_diff: bool,
    /// `[record]`: recording starts with each session and is saved on exit.
    record: Option<config::Record>,
    /// The other ELFs started with this one (their boards run in child processes).
    peers: Vec<PathBuf>,
    /// The simulation has a GDB server on `gdb_port`.
    gdb: bool,
    gdb_port: u16,
    /// `[sim] attach`: the `e200-sim serve` to control.
    attach: Option<Endpoint>,
    /// Run speed, a multiple of real time, and run-as-fast-as-possible.
    speed: f64,
    max: bool,
    /// `[calibration]`: where the A2L is and the XCP CAN ids.
    cal_cfg: config::Calibration,
    /// Scheduled images: (virtual ns, file), soonest first.
    shots: Vec<(u64, PathBuf)>,
    clips: Vec<Clip>,
    /// Toolbar videos are scaled to virtual time.
    scaled: bool,
    /// A screenshot has been asked for and not yet delivered.
    in_flight: bool,
    /// The hold last given to the harness.
    hold: Option<u64>,
    stop_at: Option<u64>,
    stopped_at_end: bool,
    /// Close the window once everything scheduled is done.
    exit: bool,
    exiting: bool,
    /// Videos still being finished by ffmpeg.
    finishing: Vec<thread::JoinHandle<()>>,
    plot: plot::Plot,
    show_plot: bool,
}

impl View {
    /// The .a2l files next to this window's ELF and its peers, in order.
    fn a2l_files(&self) -> Vec<PathBuf> {
        std::iter::once(&self.elf)
            .chain(&self.peers)
            .map(|e| e.with_extension("a2l"))
            .filter(|a| a.is_file())
            .collect()
    }

    /// Start xcp-client with one server connection per A2L.
    fn launch_xcp(&self, a2ls: &[PathBuf]) {
        let exe = std::env::var("XCP_CLIENT").unwrap_or_else(|_| "xcp-client".into());
        let mut cmd = std::process::Command::new(&exe);
        for a in a2ls {
            cmd.arg("--a2l").arg(a);
        }
        #[cfg(windows)]
        win::quiet(&mut cmd);
        // Point xcp-client at the CAN interface this board is bound to.
        if let Ok(Some(iface)) = self.can_bind.resolve() {
            let session = std::env::temp_dir()
                .join(format!("devkit-sil-xcp-{}.toml", std::process::id()));
            let text = format!("[connection]\ntransport = \"socketcan\"\ntarget = \"{iface}\"\n");
            if std::fs::write(&session, text).is_ok() {
                cmd.arg("--config").arg(&session);
            }
        }
        if let Err(e) = cmd.spawn() {
            self.session.board.lock().expect("board lock").status = format!("{exe}: {e}");
        }
    }

    /// The calibration watcher for this ELF, if it has an A2L with
    /// scalar calibrations.
    fn snoop(&self) -> Option<xcp::Snoop> {
        let path = self.cal_cfg.a2l.clone().unwrap_or_else(|| self.elf.with_extension("a2l"));
        let a2l = xcp::A2l::load(&path).ok()?;
        (!a2l.chars.is_empty()).then(|| xcp::Snoop::new(a2l, self.cal_cfg.cmd_id, self.cal_cfg.res_id))
    }

    fn start_session(&mut self) {
        self.session = Session::start(Setup {
            elf: self.elf.clone(),
            can: self.can_bind.clone(),
            gdb: self.gdb.then_some(self.gdb_port),
            snoop: self.snoop(),
            attach: self.attach.clone(),
            rv1: self.pot as u16,
        });
        self.push_pace();
        self.hold = None;
    }

    fn load(&mut self, elf: PathBuf) {
        self.session.end();
        self.elf = elf;
        self.save_cfg_recording();
        self.start_session();
        self.sent_pot = None;
        self.switches = [false; 2];
        if self.record.is_some() {
            self.start_recording();
        }
    }

    fn stop_sim(&mut self) {
        self.session.end();
        self.save_cfg_recording();
        set_status(&self.session.board, "simulation stopped");
    }

    /// Hands the speed to the harness; pacing starts over from here.
    fn push_pace(&self) {
        let (speed, max) = (self.speed, self.max);
        self.session.ctrl.update(|s| {
            s.speed = speed;
            s.max = max;
            s.pace_gen += 1;
        });
    }

    fn start_recording(&self) {
        let mut board = self.session.board.lock().expect("board lock");
        board.rec = Some(Recording::new(self.elf.display().to_string()));
        board.status = "recording".into();
    }

    /// Stops recording and returns what was recorded.
    fn take_recording(&self) -> Option<Recording> {
        self.session.board.lock().expect("board lock").rec.take()
    }

    fn save_recording(&self, rec: &Recording, base: &Path, formats: &[Format]) {
        let status = match rec.save_all(base, formats) {
            Ok(files) => format!(
                "saved {} samples, {} calibration events to {}",
                rec.samples.len(),
                rec.cal.len(),
                files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(", ")
            ),
            Err(e) => format!("could not save recording: {e}"),
        };
        eprintln!("{status}");
        set_status(&self.session.board, status);
    }

    fn save_cfg_recording(&self) {
        if let (Some(r), Some(mut rec)) = (&self.record, self.take_recording()) {
            if !r.calibrations {
                rec.cal.clear();
            }
            self.save_recording(&rec, &r.file, &r.formats);
        }
    }

    /// Stops the recording and asks where to save it: the name chosen is
    /// written as both .mf4 and .h5.
    fn save_recording_as(&self) {
        let Some(rec) = self.take_recording() else {
            return;
        };
        let stem = self
            .elf
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "recording".into());
        let path = rfd::FileDialog::new()
            .set_title("Save recording (writes .mf4 and .h5)")
            .set_file_name(&stem)
            .save_file();
        match path {
            Some(path) => self.save_recording(&rec, &path, &[Format::Mf4, Format::H5]),
            // Cancelled: keep the samples so they can be saved later.
            None => self.session.board.lock().expect("board lock").rec = Some(rec),
        }
    }

    fn recording(&self) -> Option<usize> {
        let board = self.session.board.lock().expect("board lock");
        board.rec.as_ref().map(|r| r.samples.len())
    }

    /// `<elf>_<t>s.<ext>` in the working directory, for toolbar captures.
    fn capture_name(&self, t: u64, ext: &str) -> PathBuf {
        let stem = self.elf.file_stem().unwrap_or_default().to_string_lossy();
        PathBuf::from(format!("{stem}_{:.3}s.{ext}", t as f64 / 1e9))
    }

    /// The toolbar video, if one is running.
    fn manual_clip(&mut self) -> Option<&mut Clip> {
        self.clips.iter_mut().find(|c| !c.done && c.stop == u64::MAX)
    }

    /// Ends a clip and finishes its file in the background.
    fn finish_clip(&mut self, i: usize) {
        self.clips[i].done = true;
        if let Some(v) = self.clips[i].video.take() {
            let board = Arc::clone(&self.session.board);
            self.finishing.push(thread::spawn(move || {
                let status = v.finish().unwrap_or_else(|e| e);
                eprintln!("{status}");
                set_status(&board, status);
            }));
        } else {
            set_status(&self.session.board, format!("{}: no frames captured", self.clips[i].file.display()));
        }
    }

    /// Where the harness must hold next so the window can capture: the
    /// next image, the next frame of a scaled video, and `stop_at`.
    fn next_hold(&self) -> Option<u64> {
        let shots = self.shots.iter().map(|s| s.0);
        let clips = self
            .clips
            .iter()
            .filter(|c| !c.done && c.scaled)
            .map(|c| c.next.max(c.start));
        let stop = self.stop_at.filter(|_| !self.stopped_at_end);
        shots.chain(clips).chain(stop).min()
    }

    /// Takes a captured frame at virtual time `t`: saves the images due and
    /// feeds the videos.
    fn on_frame(&mut self, t: u64, img: &egui::ColorImage) {
        let (due, later): (Vec<_>, Vec<_>) = self.shots.drain(..).partition(|s| s.0 <= t);
        self.shots = later;
        for (_, file) in due {
            let status = match capture::save_image(img, &file) {
                Ok(()) => format!("saved {} at t = {:.3} s", file.display(), t as f64 / 1e9),
                Err(e) => e,
            };
            eprintln!("{status}");
            set_status(&self.session.board, status);
        }
        for i in 0..self.clips.len() {
            let c = &mut self.clips[i];
            if c.done || t < c.start {
                continue;
            }
            let count = if c.scaled {
                let mut n = 0;
                while c.next <= t && c.next < c.stop {
                    n += 1;
                    c.next += c.period();
                }
                n
            } else if t < c.stop {
                let wall0 = *c.wall0.get_or_insert_with(Instant::now);
                let due = (wall0.elapsed().as_secs_f64() * f64::from(c.fps)) as u64 + 1;
                due.saturating_sub(c.video.as_ref().map_or(0, |v| v.frames)) as u32
            } else {
                0
            };
            if count > 0 {
                match &mut c.video {
                    Some(v) => v.push(img, count),
                    None => match capture::Video::start(&c.file, c.fps, img) {
                        Ok(mut v) => {
                            v.push(img, count - 1);
                            c.video = Some(v);
                        }
                        Err(e) => {
                            c.done = true;
                            eprintln!("{e}");
                            set_status(&self.session.board, e);
                            continue;
                        }
                    },
                }
            }
            if (c.scaled && c.next >= c.stop) || (!c.scaled && t >= c.stop) {
                self.finish_clip(i);
            }
        }
    }

    /// Before drawing: takes delivered screenshots and moves the hold on.
    fn capture_begin(&mut self, ctx: &egui::Context, t: u64) {
        let shots: Vec<(egui::UserData, Arc<egui::ColorImage>)> = ctx.input(|i| {
            i.raw
                .events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Screenshot { user_data, image, .. } => Some((user_data.clone(), Arc::clone(image))),
                    _ => None,
                })
                .collect()
        });
        for (data, img) in shots {
            match data.data.as_ref().and_then(|d| d.downcast_ref::<Shot>()) {
                Some(Shot::Sync(t)) => {
                    self.in_flight = false;
                    self.on_frame(*t, &img);
                }
                Some(Shot::Manual(path)) => {
                    let status = match capture::save_image(&img, path) {
                        Ok(()) => format!("saved {}", path.display()),
                        Err(e) => e,
                    };
                    set_status(&self.session.board, status);
                }
                None => {}
            }
        }
        // Unscaled videos past their end get no more frames.
        for i in 0..self.clips.len() {
            if !self.clips[i].done && !self.clips[i].scaled && t >= self.clips[i].stop {
                self.finish_clip(i);
            }
        }
        if let Some(stop) = self.stop_at {
            if !self.stopped_at_end && t >= stop {
                self.stopped_at_end = true;
                self.stop();
                set_status(&self.session.board, format!("stopped at t = {:.3} s", t as f64 / 1e9));
            }
        }
        let hold = self.next_hold();
        if hold != self.hold {
            self.hold = hold;
            self.session.ctrl.update(|s| s.hold_at = hold);
        }
    }

    /// After drawing: asks for a screenshot of this frame when one is due,
    /// and closes the window when a `[sim] exit` run is done.
    fn capture_end(&mut self, ctx: &egui::Context, t: u64) {
        let alive = !self.session.ctrl.quitting();
        let held = self.hold.is_some_and(|h| t >= h);
        let wall = self.clips.iter().any(|c| !c.done && !c.scaled && t >= c.start && t < c.stop);
        if alive && !self.in_flight && (held || wall) {
            self.in_flight = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(Shot::Sync(t))));
        }
        let pending = !self.shots.is_empty() || self.clips.iter().any(|c| !c.done);
        let at_end = self.stop_at.is_none() || self.stopped_at_end;
        if self.exit && !self.exiting && !pending && at_end && !self.in_flight {
            self.exiting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// RV1 and the user switches SW1/SW2, driven through the harness.
    fn input_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("inputs").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("RV1");
                ui.add(egui::Slider::new(&mut self.pot, 0..=4095).text("travel"));
                ui.separator();
                for (i, pressed) in self.switches.iter_mut().enumerate() {
                    let mut now = *pressed;
                    ui.toggle_value(&mut now, format!("SW{}", i + 1))
                        .on_hover_text("Click to press and hold; click again to release");
                    if now != *pressed {
                        *pressed = now;
                        self.session.board.lock().expect("board lock").sw[i] = now;
                        self.session
                            .ctrl
                            .drive(&format!("part:SW{}", i + 1), u32::from(now));
                    }
                }
            });
        });
        if self.sent_pot != Some(self.pot) {
            self.session.ctrl.drive("part:RV1", self.pot);
            self.session.board.lock().expect("board lock").rv1 = self.pot as u16;
            self.sent_pot = Some(self.pot);
        }
    }

    fn menu_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("menu").show(ctx, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button("File", |ui| {
                    if ui.button("Load ELF…").clicked() {
                        ui.close();
                        let start = self.elf.parent().map(Path::to_path_buf);
                        let mut dialog = rfd::FileDialog::new()
                            .set_title("Load ELF")
                            .add_filter("ELF", &["elf"])
                            .add_filter("All files", &["*"]);
                        if let Some(dir) = start {
                            dialog = dialog.set_directory(dir);
                        }
                        if let Some(path) = dialog.pick_file() {
                            self.load(path);
                        }
                    }
                    if ui.button("Reload").clicked() {
                        ui.close();
                        self.load(self.elf.clone());
                    }
                    ui.separator();
                    if ui.button("Quit").clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
                ui.menu_button("Simulation", |ui| {
                    let running = self.session.ctrl.running();
                    if ui.add_enabled(!running, egui::Button::new("Run")).clicked() {
                        self.run();
                        ui.close();
                    }
                    if ui.add_enabled(running, egui::Button::new("Stop")).clicked() {
                        self.stop();
                        ui.close();
                    }
                    if ui
                        .add_enabled(!running, egui::Button::new("Step"))
                        .clicked()
                    {
                        self.step();
                        ui.close();
                    }
                    let a2ls = self.a2l_files();
                    if !a2ls.is_empty() {
                        ui.separator();
                        let label = format!("Launch XCP client ({} A2L)", a2ls.len());
                        if ui.button(label).on_hover_text(
                            a2ls.iter().map(|a| a.display().to_string()).collect::<Vec<_>>().join("\n"),
                        ).clicked() {
                            self.launch_xcp(&a2ls);
                            ui.close();
                        }
                    }
                });
                ui.menu_button("Record", |ui| {
                    let rec = self.recording();
                    if ui
                        .add_enabled(rec.is_none(), egui::Button::new("Start recording"))
                        .on_hover_text("Sample D7, SW1, SW2 and RV1 at every 1 ms SYNC, and XCP calibrations")
                        .clicked()
                    {
                        self.start_recording();
                        ui.close();
                    }
                    if ui
                        .add_enabled(rec.is_some(), egui::Button::new("Stop and save…"))
                        .on_hover_text("Save as both .mf4 (MDF4) and .h5 (HDF5)")
                        .clicked()
                    {
                        ui.close();
                        self.save_recording_as();
                    }
                    if ui
                        .add_enabled(rec.is_some(), egui::Button::new("Discard"))
                        .clicked()
                    {
                        self.take_recording();
                        ui.close();
                    }
                });
                ui.menu_button("Settings", |ui| {
                    ui.label(format!("CAN bus on the host ({})", hostcan::KIND));
                    let before = self.can_bind.clone();
                    let mut bind = before.clone();
                    ui.radio_value(&mut bind, CanBind::Auto, "Auto: can0 if present, else vcan0");
                    ui.radio_value(&mut bind, CanBind::Iface("vcan0".into()), "vcan0");
                    ui.radio_value(&mut bind, CanBind::Iface("can0".into()), "can0");
                    ui.horizontal(|ui| {
                        let custom = CanBind::Iface(self.can_custom.clone());
                        ui.radio_value(&mut bind, custom, "Other:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.can_custom).desired_width(80.0),
                        );
                    });
                    ui.radio_value(&mut bind, CanBind::Off, "Off (log only)");
                    match before.resolve() {
                        Ok(Some(i)) => ui.weak(format!("bound to {i}")),
                        Ok(None) => ui.weak("not bound"),
                        Err(e) => ui.weak("interface missing").on_hover_text(e),
                    };
                    if bind != before {
                        self.can_bind = bind;
                        ui.close();
                        // A stopped simulation takes the new bus when it is started.
                        if !self.session.ctrl.quitting() {
                            self.load(self.elf.clone());
                        }
                    }
                });
                ui.menu_button("View", |ui| {
                    ui.checkbox(&mut self.show_plot, "Plot");
                    ui.checkbox(&mut self.show_can, "CAN Frames");
                    ui.add_enabled(
                        self.show_can,
                        egui::Checkbox::new(&mut self.can_popped, "Pop out CAN Frames"),
                    );
                    ui.separator();
                    if ui.button("⟳ Rotate board").clicked() {
                        self.rotation = (self.rotation + 1) % 4;
                    }
                });
            });
        });
    }

    /// Two rows. Top: running the simulation (run control, speed, time,
    /// start and stop). Bottom: getting data out (screenshot, video, recording) and
    /// the connections (GDB, CAN).
    fn tool_bar(&mut self, ctx: &egui::Context, t: u64, speedup: f64) {
        egui::TopBottomPanel::top("tools").show(ctx, |ui| {
            let running = self.session.ctrl.running();
            let alive = !self.session.ctrl.quitting();
            ui.horizontal(|ui| {
                if ui.add_enabled(!running, egui::Button::new("▶ Run")).clicked() {
                    self.run();
                }
                if ui.add_enabled(running, egui::Button::new("⏹ Stop")).clicked() {
                    self.stop();
                }
                if ui
                    .add_enabled(!running, egui::Button::new("⏭ Step"))
                    .on_hover_text("Run one 1 ms lockstep quantum")
                    .clicked()
                {
                    self.step();
                }
                ui.separator();
                ui.label("Speed");
                let sp = ui
                    .add_enabled(
                        !self.max,
                        egui::DragValue::new(&mut self.speed)
                            .range(0.01..=1000.0)
                            .speed(0.05)
                            .max_decimals(2)
                            .suffix("×"),
                    )
                    .on_hover_text("Multiple of real time: 2 runs twice as fast, 0.5 half as fast");
                let mx = ui
                    .checkbox(&mut self.max, "max")
                    .on_hover_text("Run as fast as the host allows");
                if sp.changed() || mx.changed() {
                    self.push_pace();
                }
                let actual = if running && alive {
                    format!("{speedup:>6.2}× actual")
                } else {
                    "     —× actual".into()
                };
                ui.monospace(actual).on_hover_text("Virtual time over wall time, last 0.5 s");
                ui.separator();
                ui.monospace(format!("t = {:>10.3} s", t as f64 / 1e9));
                ui.separator();
                if alive {
                    if ui.button("⏏ Power off").on_hover_text("End the simulation").clicked() {
                        self.stop_sim();
                    }
                } else if ui.button("⏻ Power on").on_hover_text("Start the loaded ELF from reset").clicked() {
                    self.load(self.elf.clone());
                }
                let name = self
                    .elf
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ui.label(name).on_hover_text(self.elf.display().to_string());
            });
            ui.horizontal(|ui| {
                if ui
                    .button("⟳ Rotate")
                    .on_hover_text("Rotate the board 90° clockwise")
                    .clicked()
                {
                    self.rotation = (self.rotation + 1) % 4;
                }
                ui.separator();
                if ui
                    .button("📷 Screenshot")
                    .on_hover_text("Save the window as PNG in the working directory")
                    .clicked()
                {
                    let path = self.capture_name(t, "png");
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(Shot::Manual(path))));
                }
                let recording_video = self.manual_clip().map(|c| c.video.as_ref().map_or(0.0, |v| v.seconds()));
                match recording_video {
                    Some(secs) => {
                        if ui
                            .button(egui::RichText::new(format!("⏹ Video {secs:.1} s")).color(egui::Color32::from_rgb(220, 40, 40)))
                            .clicked()
                        {
                            if let Some(i) = self.clips.iter().position(|c| !c.done && c.stop == u64::MAX) {
                                self.finish_clip(i);
                            }
                        }
                    }
                    None => {
                        if ui
                            .add_enabled(alive, egui::Button::new("⏺ Video"))
                            .on_hover_text("Record the window as WebM (VP9) in the working directory")
                            .clicked()
                        {
                            let file = self.capture_name(t, "webm");
                            self.clips.push(Clip {
                                file,
                                start: t,
                                stop: u64::MAX,
                                fps: 30,
                                scaled: self.scaled,
                                video: None,
                                next: t,
                                wall0: None,
                                done: false,
                            });
                        }
                    }
                }
                ui.checkbox(&mut self.scaled, "scaled").on_hover_text(
                    "Take frames on virtual time, so the video plays at 1× whatever the run speed",
                );
                ui.separator();
                match self.recording() {
                    Some(n) => {
                        ui.colored_label(egui::Color32::from_rgb(220, 40, 40), format!("● REC {n}"));
                        if ui.button("Save…").on_hover_text("Stop and save as .mf4 and .h5").clicked() {
                            self.save_recording_as();
                        }
                    }
                    None => {
                        if ui
                            .button("● Record")
                            .on_hover_text("Sample D7, SW1, SW2, RV1 at every 1 ms SYNC, and XCP calibrations")
                            .clicked()
                        {
                            self.start_recording();
                        }
                    }
                }
                ui.separator();
                let own = self.attach.is_none();
                let gdb_toggled = ui
                    .add_enabled(own, egui::Checkbox::new(&mut self.gdb, "GDB server"))
                    .on_hover_text(format!("Restart with a GDB server: target remote 127.0.0.1:{}", self.gdb_port))
                    .changed();
                ui.add_enabled(own && !self.gdb, egui::DragValue::new(&mut self.gdb_port).range(1024..=65535));
                // The GDB server opens with the simulation, so a running one restarts.
                if gdb_toggled && alive {
                    self.load(self.elf.clone());
                }
                ui.separator();
                if !alive {
                    // The bus can be changed before the simulation starts.
                    self.can_picker(ui);
                } else {
                    let host = self.session.board.lock().expect("board lock").can_host.clone();
                    match host.unwrap_or_else(|| self.can_bind.resolve()) {
                        Ok(Some(i)) => ui.label(format!("CAN ⇄ {i}")).on_hover_text("Power off to change the CAN bus"),
                        Ok(None) => ui.weak("CAN not bound"),
                        Err(e) => ui
                            .colored_label(ui.visuals().warn_fg_color, "CAN not connected")
                            .on_hover_text(e),
                    };
                }
            });
        });
    }

    /// The toolbar's CAN bus editor, shown while the simulation is stopped.
    fn can_picker(&mut self, ui: &mut egui::Ui) {
        ui.label("CAN ⇄");
        let mut bind = self.can_bind.clone();
        let text = match &bind {
            CanBind::Off => "off".to_string(),
            CanBind::Auto => "auto".to_string(),
            CanBind::Iface(n) => n.clone(),
        };
        egui::ComboBox::from_id_salt("can_bind")
            .selected_text(text)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut bind, CanBind::Auto, "auto (can0, else vcan0)");
                for name in hostcan::ifaces() {
                    let iface = CanBind::Iface(name.clone());
                    ui.selectable_value(&mut bind, iface, name);
                }
                ui.selectable_value(&mut bind, CanBind::Off, "off (log only)");
            });
        let edit = ui
            .add(
                egui::TextEdit::singleline(&mut self.can_custom)
                    .hint_text("other, e.g. vcan1")
                    .desired_width(80.0),
            )
            .on_hover_text("Type an interface name and press Enter");
        if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            let name = self.can_custom.trim();
            if !name.is_empty() {
                bind = CanBind::parse(name);
            }
        }
        self.can_bind = bind;
        if let Err(e) = self.can_bind.resolve() {
            ui.colored_label(ui.visuals().warn_fg_color, "missing").on_hover_text(e);
        }
    }

    fn run(&self) {
        self.session.ctrl.update(|s| s.running = true);
    }

    fn stop(&self) {
        self.session.ctrl.update(|s| {
            s.running = false;
            s.steps = 0;
        });
    }

    fn step(&self) {
        self.session.ctrl.update(|s| s.steps += 1);
    }

    /// The floating CAN window, when it is popped out.
    fn can_window(&mut self, ctx: &egui::Context) {
        if !self.show_can || !self.can_popped {
            return;
        }
        let mut open = true;
        egui::Window::new("CAN Frames")
            .open(&mut open)
            .default_size([560.0, 320.0])
            .show(ctx, |ui| self.can_contents(ui));
        self.show_can = open;
    }

    /// Frame count, Clear, Dock/Pop out, and the frames in `candump -ta` form.
    fn can_contents(&mut self, ui: &mut egui::Ui) {
        let mut board = self.session.board.lock().expect("board lock");
        ui.horizontal(|ui| {
            if !self.can_popped {
                ui.strong("CAN Frames");
            }
            ui.label(format!("{} frames", board.can.len()));
            if ui.button("Clear").clicked() {
                board.can.clear();
            }
            let label = if self.can_popped { "Dock" } else { "Pop out" };
            if ui.button(label).clicked() {
                self.can_popped = !self.can_popped;
            }
            if !self.can_popped && ui.button("✕").on_hover_text("Close (reopen from View)").clicked() {
                self.show_can = false;
            }
            ui.separator();
            if ui.button("Load DBC…").clicked() {
                let mut dialog = rfd::FileDialog::new()
                    .set_title("Load DBC")
                    .add_filter("CAN database", &["dbc", "DBC"]);
                if let Some(dir) = self.elf.parent() {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(path) = dialog.pick_file()
                {
                    match std::fs::read(&path)
                        .map_err(|e| e.to_string())
                        .and_then(|b| dbc::Dbc::parse(&String::from_utf8_lossy(&b)))
                    {
                        Ok(d) => {
                            let name = path.file_name().unwrap_or_default().to_string_lossy();
                            self.decoder = Some(dbc::Decoder::new(d, name.into_owned()));
                        }
                        Err(e) => board.status = format!("DBC {}: {e}", path.display()),
                    }
                }
            }
            if let Some(d) = &self.decoder {
                ui.weak(&d.name);
                if ui.small_button("✕").on_hover_text("Unload the DBC").clicked() {
                    self.decoder = None;
                }
            }
            if self.decoder.is_some() {
                ui.checkbox(&mut self.can_diff, "diff")
                    .on_hover_text("Highlight a changed value in amber for 1 s");
                ui.checkbox(&mut self.can_raw, "Raw dump");
            }
        });
        ui.separator();
        if let (Some(d), false) = (&self.decoder, self.can_raw) {
            drop(board);
            signal_table(ui, d, self.can_diff);
            return;
        }
        let row = ui.text_style_height(&egui::TextStyle::Monospace);
        egui::ScrollArea::both()
            .id_salt("can")
            .stick_to_bottom(true)
            .auto_shrink(false)
            .show_rows(ui, row, board.can.len(), |ui, range| {
                for line in &board.can[range] {
                    ui.monospace(line);
                }
            });
    }

    fn new(cc: &eframe::CreationContext<'_>, cfg: Config, peers: Vec<PathBuf>) -> Self {
        let image = image::load_from_memory(BOARD_JPEG).expect("board jpeg");
        let rgba = image.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        let texture =
            cc.egui_ctx
                .load_texture("devkit-mpc5744p", color, egui::TextureOptions::LINEAR);
        let can = CanBind::parse(&cfg.sim.can);
        let mut plot = plot::Plot::new(cfg.plot.window.clamp(0.01, HIST as f64 / 1000.0));
        for s in &cfg.plot.signals {
            for a in s.axis.iter().filter_map(|a| plot::Axis::parse(a)) {
                plot.set(&s.name, a);
            }
        }
        let mut status = None;
        let decoder = cfg.sim.dbc.as_ref().and_then(|p| {
            match std::fs::read(p).map_err(|e| e.to_string()).and_then(|b| dbc::Dbc::parse(&String::from_utf8_lossy(&b))) {
                Ok(d) => Some(dbc::Decoder::new(d, p.file_name().unwrap_or_default().to_string_lossy().into_owned())),
                Err(e) => {
                    status = Some(format!("DBC {}: {e}", p.display()));
                    None
                }
            }
        });
        let mut shots: Vec<(u64, PathBuf)> = cfg.image.iter().map(|i| (i.at_ns(), i.file.clone())).collect();
        shots.sort_by_key(|s| s.0);
        let clips = cfg
            .video
            .iter()
            .map(|v| Clip {
                file: v.file.clone(),
                start: config::secs_ns(v.start),
                stop: config::secs_ns(v.stop),
                fps: v.fps.clamp(1, 120),
                scaled: v.scaled,
                video: None,
                next: config::secs_ns(v.start),
                wall0: None,
                done: false,
            })
            .collect();
        let mut view = Self {
            session: Session::stopped(),
            elf: cfg.sim.elf[0].clone(),
            can_custom: match &can {
                CanBind::Iface(i) => i.clone(),
                _ => "slcan0".into(),
            },
            can_bind: can,
            texture,
            show_can: true,
            can_popped: true,
            rotation: 0,
            decoder,
            can_raw: false,
            can_diff: false,
            pot: 2048,
            sent_pot: None,
            switches: [false; 2],
            record: cfg.record,
            peers,
            gdb: cfg.sim.gdb.is_some(),
            gdb_port: cfg.sim.gdb.unwrap_or(1234),
            attach: cfg.sim.attach.clone(),
            speed: cfg.sim.speed,
            max: cfg.sim.max,
            cal_cfg: cfg.calibration,
            shots,
            clips,
            scaled: true,
            in_flight: false,
            hold: None,
            stop_at: cfg.sim.stop_at.map(config::secs_ns),
            stopped_at_end: false,
            exit: cfg.sim.exit,
            exiting: false,
            finishing: Vec::new(),
            plot,
            show_plot: cfg.plot.show,
        };
        if cfg.sim.start {
            // Hold at the first capture before the first quantum runs.
            let hold = view.next_hold();
            view.start_session();
            view.hold = hold;
            view.session.ctrl.update(|s| s.hold_at = hold);
            if view.record.is_some() {
                view.start_recording();
            }
        }
        if let Some(s) = status {
            set_status(&view.session.board, s);
        }
        view
    }
}

impl eframe::App for View {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint();
        let board = self
            .session
            .board
            .lock()
            .expect("board lock")
            .clone_lights();
        self.capture_begin(ctx, board.t);
        self.menu_bar(ctx);
        self.tool_bar(ctx, board.t, board.speedup);
        self.input_bar(ctx);
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.label(&board.status);
        });
        let frames = std::mem::take(&mut self.session.board.lock().expect("board lock").frames);
        if let Some(d) = &mut self.decoder {
            frames.iter().for_each(|f| d.feed(f));
        }
        self.can_window(ctx);
        if self.show_plot {
            egui::SidePanel::right("plot")
                .resizable(true)
                .default_width(ctx.content_rect().width() * 0.38)
                .min_width(260.0)
                .show(ctx, |ui| {
                    let b = self.session.board.lock().expect("board lock");
                    self.plot.learn(&b.cal);
                    ui.horizontal(|ui| {
                        ui.strong("Channels");
                        ui.add(
                            egui::DragValue::new(&mut self.plot.window)
                                .range(0.01..=HIST as f64 / 1000.0)
                                .speed(0.1)
                                .suffix(" s"),
                        )
                        .on_hover_text("Time across the plot");
                    });
                    self.plot.table(ui, &b.hist, &b.cal);
                    ui.separator();
                    self.plot.draw(ui, &b.hist, &b.cal, b.t as f64 / 1e9);
                });
        }
        if self.show_can && !self.can_popped {
            // Docked under the board; drag the top edge to resize it.
            egui::TopBottomPanel::bottom("can")
                .resizable(true)
                .default_height(220.0)
                .min_height(80.0)
                .max_height(ctx.content_rect().height() * 0.8)
                .show(ctx, |ui| self.can_contents(ui));
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            let available = ui.available_size();
            let rot = self.rotation;
            let mut image_size = self.texture.size_vec2();
            if rot % 2 == 1 {
                image_size = egui::vec2(image_size.y, image_size.x);
            }
            let scale = (available.x / image_size.x).min(available.y / image_size.y);
            let size = image_size * scale;
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            // Image fraction (x, y) to a point on screen, turned `rot`
            // quarter turns clockwise.
            let at = |v: egui::Vec2| {
                let (mut x, mut y) = (v.x, v.y);
                for _ in 0..rot {
                    (x, y) = (1.0 - y, x);
                }
                rect.min + rect.size() * egui::vec2(x, y)
            };
            let mut mesh = egui::Mesh::with_texture(self.texture.id());
            for (x, y) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: at(egui::vec2(x, y)),
                    uv: egui::pos2(x, y),
                    color: egui::Color32::WHITE,
                });
            }
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(0, 2, 3);
            ui.painter().add(egui::Shape::mesh(mesh));
            let center = at(egui::vec2(D7_X, D7_Y));
            let radius = (rect.width().min(rect.height()) * 0.012).max(6.0);
            paint_channel(
                ui,
                center + egui::vec2(-radius * 0.7, 0.0),
                radius,
                board.red,
                egui::Color32::from_rgb(220, 30, 30),
            );
            paint_channel(
                ui,
                center,
                radius,
                board.green,
                egui::Color32::from_rgb(30, 200, 50),
            );
            paint_channel(
                ui,
                center + egui::vec2(radius * 0.7, 0.0),
                radius,
                board.blue,
                egui::Color32::from_rgb(40, 80, 230),
            );
            // One LED per J1 pad, a little under half the pin pitch wide so
            // neighbours never overlap. Lit when its pad is high and PB6 low.
            let board_w = if rot % 2 == 1 { rect.height() } else { rect.width() };
            let pitch = board_w * 15.7 / 746.0;
            for (i, (_, _, x, y, c)) in J1_LEDS.iter().enumerate() {
                let center = at(egui::vec2(*x, *y));
                let on = board.j1[i] && board.j1_return_low;
                ui.painter().circle_stroke(
                    center,
                    pitch * 0.45,
                    egui::Stroke::new(1.0, egui::Color32::WHITE),
                );
                paint_channel(
                    ui,
                    center,
                    pitch * 0.42,
                    on,
                    egui::Color32::from_rgb(c[0], c[1], c[2]),
                );
                if on {
                    ui.painter().circle_filled(
                        center,
                        pitch * 0.7,
                        egui::Color32::from_rgba_unmultiplied(c[0], c[1], c[2], 60),
                    );
                }
            }
        });
        self.capture_end(ctx, board.t);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.session.ctrl.shutdown();
        self.save_cfg_recording();
        for i in 0..self.clips.len() {
            if !self.clips[i].done {
                self.finish_clip(i);
            }
        }
        for h in self.finishing.drain(..) {
            let _ = h.join();
        }
    }
}

impl Board {
    fn clone_lights(&self) -> Board {
        Board {
            red: self.red,
            green: self.green,
            blue: self.blue,
            j1: self.j1,
            j1_return_low: self.j1_return_low,
            status: self.status.clone(),
            t: self.t,
            speedup: self.speedup,
            ..Default::default()
        }
    }
}

/// Message, signal, rate and value for every signal in the DBC, one row each,
/// updated in place.
fn signal_table(ui: &mut egui::Ui, d: &dbc::Decoder, diff: bool) {
    use egui_extras::{Column, TableBuilder};
    let amber = egui::Color32::from_rgb(255, 176, 0);
    let row_h = ui.text_style_height(&egui::TextStyle::Monospace) + 4.0;
    let rows: Vec<(&dbc::Message, &dbc::Signal)> = d
        .dbc
        .messages
        .values()
        .flat_map(|m| m.signals.iter().map(move |s| (m, s)))
        .collect();
    TableBuilder::new(ui)
        .id_salt("can-signals")
        .striped(true)
        .resizable(true)
        .auto_shrink(false)
        .column(Column::auto().at_least(140.0))
        .column(Column::auto().at_least(160.0))
        .column(Column::auto().at_least(80.0))
        .column(Column::remainder())
        .header(row_h, |mut h| {
            for t in ["Message", "Signal", "Rate", "Value"] {
                h.col(|ui| {
                    ui.strong(t);
                });
            }
        })
        .body(|body| {
            body.rows(row_h, rows.len(), |mut row| {
                let (m, s) = rows[row.index()];
                let st = d.state.get(&m.id);
                let id = m.id & !dbc::EXT_FLAG;
                row.col(|ui| {
                    ui.monospace(format!("{id:03X} {}", m.name));
                });
                row.col(|ui| {
                    ui.monospace(&s.name);
                });
                row.col(|ui| {
                    let rate = st.and_then(|st| st.rate());
                    ui.monospace(rate.map_or("—".into(), |r| format!("{r:.1} Hz")));
                });
                row.col(|ui| match st.and_then(|st| st.last.get(&s.name)) {
                    Some((v, changed)) => {
                        let mut text = egui::RichText::new(v).monospace();
                        if diff && changed.elapsed() < Duration::from_secs(1) {
                            text = text.background_color(amber).color(egui::Color32::BLACK);
                        }
                        ui.label(text);
                    }
                    None => {
                        ui.weak("—");
                    }
                });
            });
        });
}

fn paint_channel(ui: &egui::Ui, center: egui::Pos2, radius: f32, on: bool, color: egui::Color32) {
    let color = if on {
        color
    } else {
        egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 40)
    };
    ui.painter().circle_filled(center, radius, color);
}

/// The harness thread: one simulation from start to end.
fn simulate(board: Arc<Mutex<Board>>, ctrl: Arc<Ctrl>, setup: Setup) {
    // A crash of the simulator ends the session, not the window.
    let run = std::panic::AssertUnwindSafe(|| simulate_inner(&board, &ctrl, setup));
    let result = std::panic::catch_unwind(run)
        .unwrap_or_else(|_| Err("e200-rs crashed; the reason is on standard error".into()));
    if let (Err(e), false) = (result, ctrl.quitting()) {
        eprintln!("{e}");
        set_status(&board, e);
    }
    ctrl.shutdown();
}

/// Purpose: Build the simulation, or open the window on one a test already started.
/// Rationale: With `[sim] attach` the test owns the server; the GUI must not start its own.
/// Constraints: `e200-sim serve` takes one client at a time.
/// Reference: Req: SRS106, plans/20261224_225301_sil-tools-pytest-suite-gaps.md
fn machine(board: &Mutex<Board>, ctrl: &Ctrl, setup: &Setup) -> Result<Box<dyn Machine>, String> {
    if let Some(at) = &setup.attach {
        let remote = Remote::attach(at, &|| ctrl.quitting())?;
        // Its bus belongs to the server (`--can`).
        board.lock().expect("board lock").can_host = Some(Ok(None));
        return Ok(Box::new(remote));
    }
    // A missing interface is reported but does not stop the simulation.
    let opened = setup.can.resolve().and_then(|name| match name {
        Some(n) => hostcan::open(&n).map(|port| Some((n, port))),
        None => Ok(None),
    });
    let (port, host) = match opened {
        Ok(Some((name, port))) => (Some(port), Ok(Some(name))),
        Ok(None) => (None, Ok(None)),
        Err(e) => {
            eprintln!("CAN is not connected to the host: {e}");
            (None, Err(e))
        }
    };
    let local = Local::new(&setup.elf, port, setup.gdb)?;
    board.lock().expect("board lock").can_host = Some(host);
    Ok(Box::new(local))
}

fn simulate_inner(board: &Mutex<Board>, ctrl: &Ctrl, mut setup: Setup) -> Result<(), String> {
    let mut machine = machine(board, ctrl, &setup)?;
    let mut snoop = setup.snoop.take();
    {
        let mut b = board.lock().expect("board lock");
        b.status = match &b.can_host {
            Some(Ok(Some(i))) => format!("running, CAN bridged to {i}"),
            Some(Err(e)) => e.clone(),
            _ => "running".into(),
        };
    }
    let mut origin: Option<(u64, Instant)> = None;
    let mut pace_gen = u64::MAX;
    // (virtual ns, wall) at the start of the speed measurement.
    let mut meter: Option<(u64, Instant)> = None;
    loop {
        let t = machine.now();
        let lights = machine.lights()?;
        let frames = machine.frames()?;
        let note = machine.note();
        {
            let mut b = board.lock().expect("board lock");
            b.sync(t, lights);
            for f in &frames {
                b.can_frame(&machine::candump_log(f), &mut snoop);
            }
            if let Some(n) = note {
                eprintln!("{n}");
                b.status = n;
            }
        }
        let (speed, max, gen) = ctrl.pace();
        if gen != pace_gen {
            pace_gen = gen;
            origin = None;
            meter = None;
        }
        // Wait for the window: stopped, or held for a capture.
        let before = Instant::now();
        let mut waited = false;
        loop {
            match ctrl.turn(t, waited) {
                Turn::Quit => return Ok(()),
                Turn::Go => break,
                Turn::Hold => {
                    waited = true;
                    machine.idle()?;
                }
            }
        }
        // Pacing starts over after a stop or a capture hold.
        if waited {
            origin = None;
        }
        if before.elapsed() > Duration::from_millis(250) {
            meter = None;
        }
        if !max {
            let start = *origin.get_or_insert((t, Instant::now()));
            let virt = t.saturating_sub(start.0) as f64 / 1e9;
            ctrl.sleep_until(start.1 + Duration::from_secs_f64(virt / speed), pace_gen);
        }
        let m = *meter.get_or_insert((t, Instant::now()));
        let wall = m.1.elapsed().as_secs_f64();
        if wall >= 0.5 {
            board.lock().expect("board lock").speedup = t.saturating_sub(m.0) as f64 / 1e9 / wall;
            meter = Some((t, Instant::now()));
        }
        let drives = std::mem::take(&mut *ctrl.drives.lock().expect("drives lock"));
        for (id, value) in drives {
            machine.drive(&id, value)?;
        }
        let until = (t / QUANTUM + 1) * QUANTUM;
        while !machine.run(until)? {
            // A debugger holds the target; that time does not count.
            origin = None;
            meter = None;
            if ctrl.quitting() {
                return Ok(());
            }
        }
    }
}

impl Board {
    /// Takes over what the board shows at a SYNC, and samples it.
    fn sync(&mut self, t: u64, lights: Lights) {
        self.t = t;
        [self.red, self.green, self.blue] = lights.d7;
        self.j1 = lights.j1;
        self.j1_return_low = lights.j1_return_low;
        let sample = Sample {
            t,
            red: self.red,
            green: self.green,
            blue: self.blue,
            sw1: self.sw[0],
            sw2: self.sw[1],
            rv1: self.rv1,
        };
        if let Some(rec) = self.rec.as_mut() {
            rec.samples.push(sample);
        }
        if self.hist.len() >= HIST {
            self.hist.pop_front();
        }
        self.hist.push_back(sample);
    }

    /// Adds a CAN frame, given as a `candump -l` log line.
    fn can_frame(&mut self, line: &str, snoop: &mut Option<xcp::Snoop>) {
        let Some(text) = candump_display(line) else {
            return;
        };
        if self.can.len() >= CAN_LINES {
            self.can.drain(..CAN_LINES / 10);
        }
        self.can.push(text);
        let Some(f) = dbc::parse_log_frame(line) else {
            return;
        };
        // Calibration reads and changes, stamped with virtual time.
        for mut e in snoop.as_mut().map(|s| s.feed(&f)).into_iter().flatten() {
            e.t = self.t;
            if let Some(rec) = self.rec.as_mut() {
                rec.cal.push(e.clone());
            }
            self.status = format!(
                "calibration {} {} = {}",
                e.name,
                if e.write { "changed" } else { "read" },
                e.value
            );
            self.cal.push(e);
        }
        if self.frames.len() >= CAN_LINES {
            self.frames.drain(..CAN_LINES / 10);
        }
        self.frames.push(f);
    }
}

/// Turns a `candump -l` log line, `(1697535023.000000) can0 123#1122`, into
/// the line `candump -ta can0` prints, `(1697535023.000000)  can0  123   [2]  11 22`.
fn candump_display(log: &str) -> Option<String> {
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

fn set_status(board: &Mutex<Board>, status: impl Into<String>) {
    if let Ok(mut board) = board.lock() {
        board.status = status.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Hello World program, if it is there.
    pub fn demo() -> Option<PathBuf> {
        let elf = Path::new(env!("CARGO_MANIFEST_DIR")).join("Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf");
        if !elf.is_file() {
            eprintln!("not run: {} is missing", elf.display());
            return None;
        }
        Some(elf)
    }

    /// Power off and on at once: the GDB port must be free again.
    #[test]
    fn a_session_restarts() {
        let Some(elf) = demo() else { return };
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        for _ in 0..3 {
            let mut s = Session::start(Setup {
                elf: elf.clone(),
                can: CanBind::Off,
                gdb: Some(port),
                snoop: None,
                attach: None,
                rv1: 0,
            });
            let start = Instant::now();
            while s.board.lock().unwrap().t < 5 * QUANTUM {
                assert!(start.elapsed() < Duration::from_secs(20), "{}", s.board.lock().unwrap().status);
                thread::sleep(Duration::from_millis(2));
            }
            s.end();
            assert_eq!(s.board.lock().unwrap().status, "running");
        }
    }

    #[test]
    fn turns() {
        let c = Ctrl::new();
        assert_eq!(c.turn(0, false), Turn::Go);
        c.update(|s| s.hold_at = Some(5));
        assert_eq!((c.turn(4, true), c.turn(5, true)), (Turn::Go, Turn::Hold));
        c.update(|s| (s.hold_at, s.running, s.steps) = (None, false, 1));
        assert_eq!((c.turn(5, true), c.turn(5, true)), (Turn::Go, Turn::Hold));
        c.shutdown();
        assert_eq!(c.turn(5, false), Turn::Quit);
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
