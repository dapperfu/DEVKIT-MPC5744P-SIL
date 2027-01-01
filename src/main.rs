//! DEVKIT-MPC5744P board window on the e200-rs simulator, which runs in this
//! process (machine.rs).

use std::collections::VecDeque;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

mod bus;
mod capture;
mod chip;
mod config;
mod dbc;
mod hostcan;
mod link;
mod machine;
mod panes;
mod plot;
mod project;
mod record;
mod serve;
#[cfg(any(windows, test))]
mod socketcand;
#[cfg(windows)]
mod win;
mod xcp;
use chip::{candump_display, Lights, D7_X, D7_Y, J1_LEDS};
use config::{Config, Format};
use link::Endpoint;
use panes::Screen;
use machine::{Local, Machine, Remote};
use record::{CalEvent, Recording, Sample};

const BOARD_JPEG: &[u8] = include_bytes!("../assets/devkit-mpc5744p.jpg");

/// Lines the CAN window keeps before it drops the oldest.
const CAN_LINES: usize = 5000;

/// Virtual time between two SYNCs, in ns: the window acts on the board and
/// samples it only there.
const QUANTUM: u64 = 1_000_000;

/// Seconds of samples kept for the plot, and so the longest time scale.
const HIST_S: f64 = 60.0;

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
    /// The samples of the last HIST_S seconds, for the plot.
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
    /// A port that the Debugger pane has opened for the simulation.
    debug_on: Mutex<Option<TcpListener>>,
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
    /// Hold until the Debugger pane is attached, so that breakpoints in the
    /// start-up code work.
    debug_wait: bool,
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
                debug_wait: false,
            }),
            cv: Condvar::new(),
            drives: Mutex::new(Vec::new()),
            debug_on: Mutex::new(None),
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
            let held = state.debug_wait || state.hold_at.is_some_and(|h| t >= h);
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

/// The demo program: from the package, if this program was installed by one, else from the source tree.
fn demo_elf() -> PathBuf {
    const DEMO: &str = "Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf";
    std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.join("share/devkit-mpc5744p-sil").join(DEMO)))
        .filter(|elf| elf.is_file())
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(DEMO))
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
        cfg.sim.elf.push(demo_elf());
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
    /// The XCP pane's way onto the CAN bus.
    bus: Arc<bus::Bus>,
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
    /// The port of the Debugger pane: wait at reset until it is attached.
    debugger: Option<TcpListener>,
}

impl Session {
    fn start(mut setup: Setup) -> Self {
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
        if let Some(port) = setup.debugger.take() {
            ctrl.update(|s| s.debug_wait = true);
            *ctrl.debug_on.lock().expect("debug lock") = Some(port);
        }
        let bus = Arc::new(bus::Bus::default());
        let (b, c, x) = (Arc::clone(&board), Arc::clone(&ctrl), Arc::clone(&bus));
        let thread = Some(thread::spawn(move || {
            simulate(b, c, &x, setup);
            x.close();
        }));
        Self { board, ctrl, bus, thread }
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
        let bus = Arc::new(bus::Bus::default());
        bus.close();
        Self { board, ctrl, bus, thread: None }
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

/// An open dialog that starts in `dir`.
fn dialog(title: &str, dir: Option<&Path>) -> rfd::FileDialog {
    let d = rfd::FileDialog::new().set_title(title);
    match dir {
        Some(dir) => d.set_directory(dir),
        None => d,
    }
}

fn read_dbc(path: &Path) -> Result<dbc::Dbc, String> {
    std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|b| dbc::Dbc::parse(&String::from_utf8_lossy(&b)))
        .map_err(|e| format!("DBC {}: {e}", path.display()))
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

/// What a screenshot is taken for.
enum Shot {
    /// Scheduled images and video frames, at this virtual time.
    Sync(u64),
    /// The toolbar's screenshot button.
    Manual(PathBuf),
    /// The view that `Tour` shows.
    Screen,
}

/// Frames a view is drawn before it is captured, so that its layout is settled.
const SETTLE: u32 = 4;

/// Captures of the open views, one after the other. Each has the window to
/// itself for a moment, and virtual time stands still meanwhile.
struct Tour {
    /// Virtual time of the captures.
    t: u64,
    left: VecDeque<(Screen, PathBuf)>,
    /// Frames the first of `left` has been drawn.
    frames: u32,
    saved: Vec<String>,
}

struct View {
    session: Session,
    pot: u32,
    sent_pot: Option<u32>,
    switches: [bool; 2],
    elf: PathBuf,
    /// What could not be loaded, until it is closed.
    notice: Option<String>,
    can_bind: CanBind,
    /// Text of the custom interface field in Settings.
    can_custom: String,
    texture: egui::TextureHandle,
    /// D7 with every combination of its colours, by `chip::d7_index`.
    d7: [egui::TextureHandle; 8],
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
    tour: Option<Tour>,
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
    /// The board with its plot. Without it the tools have the window.
    show_board: bool,
    panes: panes::Panes,
    /// Screenshots that have been taken, and where egui delivers them.
    taken: Receiver<(Shot, Arc<egui::ColorImage>)>,
    deliver: Sender<(Shot, Arc<egui::ColorImage>)>,
}

impl View {
    /// The A2L files of this window's ELF and its peers, in order.
    fn a2l_files(&self) -> Vec<PathBuf> {
        let peers = self.peers.iter().map(|e| e.with_extension("a2l")).filter(|a| a.is_file());
        self.a2l().into_iter().chain(peers).collect()
    }

    /// The A2L of this board's program, if there is one.
    fn a2l(&self) -> Option<PathBuf> {
        let path = self.cal_cfg.a2l.clone().unwrap_or_else(|| self.elf.with_extension("a2l"));
        path.is_file().then_some(path)
    }

    /// The tools need the room that the floating CAN view covers. The View
    /// menu brings it back.
    fn make_room(&mut self) {
        if self.can_popped && !self.panes.any() {
            self.show_can = false;
        }
    }

    fn open_xcp(&mut self) {
        self.make_room();
        let a2l = self.a2l();
        let ids = (self.cal_cfg.cmd_id, self.cal_cfg.res_id);
        self.panes.open_xcp(&self.session.bus, &self.elf, a2l.as_deref(), ids);
    }

    /// Attaches the Debugger pane to the simulation as it is.
    fn open_debugger(&mut self) {
        self.make_room();
        match self.panes.open_debugger(&self.elf) {
            Ok(port) => *self.session.ctrl.debug_on.lock().expect("debug lock") = Some(port),
            Err(e) => set_status(&self.session.board, e),
        }
    }

    /// The switches of the board view and the two panes.
    fn pane_switches(&mut self, ui: &mut egui::Ui) {
        ui.toggle_value(&mut self.show_board, "🖥 Board").on_hover_text("The board with its plot");
        let mut xcp = self.panes.xcp_open();
        let about = "Measure and calibrate the program over the simulated CAN bus";
        if ui.toggle_value(&mut xcp, "📈 XCP").on_hover_text(about).changed() {
            if xcp { self.open_xcp() } else { self.panes.close_xcp() }
        }
        let mut debugger = self.panes.debugger_open();
        let can = panes::DEBUGGER && self.attach.is_none();
        let about = "Source-level debugger (LLDB) on the simulated processor";
        let switch = ui.add_enabled(can, egui::Button::selectable(debugger, "🐞 Debugger"));
        let switch = switch.on_hover_text(about).on_disabled_hover_text("Needs Linux, and a simulation that this program runs");
        if switch.clicked() {
            debugger = !debugger;
            if debugger { self.open_debugger() } else { self.panes.close_debugger() }
        }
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
        let debugger = self.panes.debugger_restart(&self.elf);
        self.session = Session::start(Setup {
            elf: self.elf.clone(),
            can: self.can_bind.clone(),
            gdb: self.gdb.then_some(self.gdb_port),
            snoop: self.snoop(),
            attach: self.attach.clone(),
            rv1: self.pot as u16,
            debugger,
        });
        let a2l = self.a2l();
        self.panes.xcp_restart(&self.session.bus, &self.elf, a2l.as_deref());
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

    /// Loads a program, with the A2L and DBC files in its folder.
    fn select_elf(&mut self, elf: PathBuf) {
        if !is_elf(&elf) {
            self.notice = Some(format!("{}: not an ELF file", elf.display()));
            return;
        }
        self.notice = None;
        self.cal_cfg.a2l = project::a2l(&elf);
        // The signals of another program would be wrong for this one.
        self.decoder = None;
        self.load_dbc(&project::dbcs(&elf));
        self.load(elf);
    }

    /// Takes the messages of all these files. One that cannot be read is named.
    fn load_dbc(&mut self, paths: &[PathBuf]) {
        let (mut all, mut names) = (dbc::Dbc::default(), Vec::new());
        for p in paths {
            match read_dbc(p) {
                Ok(d) => {
                    all.messages.extend(d.messages);
                    names.push(p.file_name().unwrap_or_default().to_string_lossy());
                }
                Err(e) => self.notify(e),
            }
        }
        if !names.is_empty() {
            self.decoder = Some(dbc::Decoder::new(all, names.join(", ")));
        }
    }

    fn notify(&mut self, text: String) {
        self.notice = Some(match self.notice.take() {
            Some(n) => format!("{n}\n{text}"),
            None => text,
        });
    }

    /// Chooses the program, for the menu and the toolbar.
    fn select_button(&mut self, ui: &mut egui::Ui) {
        let about = "Load a program, with the A2L, DBC and source files in its folder";
        if ui.button("Select ELF…").on_hover_text(about).clicked() {
            ui.close();
            let picked = dialog("Select ELF", self.elf.parent())
                .add_filter("ELF", &["elf", "ELF"])
                .add_filter("All files", &["*"])
                .pick_file();
            if let Some(p) = picked {
                self.select_elf(p);
            }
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
        let tour = self.tour.as_ref().map(|tour| tour.t);
        shots.chain(clips).chain(stop).chain(tour).min()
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

    /// Asks for a picture of this frame; `capture_begin` gets it.
    fn shoot(&self, ctx: &egui::Context, shot: Shot) {
        let deliver = self.deliver.clone();
        ctx.request_screenshot(move |img| {
            let _ = deliver.send((shot, img));
        });
    }

    /// The views that are open, docked or not.
    fn screens(&self) -> Vec<Screen> {
        let open = [
            (self.show_board, Screen::Sil),
            (self.panes.xcp_open(), Screen::Xcp),
            (self.panes.debugger_open(), Screen::Lldb),
        ];
        open.into_iter().filter(|(open, _)| *open).map(|(_, s)| s).collect()
    }

    /// Starts to capture every open view to a file of its own.
    fn shoot_screens(&mut self, t: u64) {
        let name = |s: Screen| {
            let stem = self.capture_name(t, "png").with_extension("");
            (s, PathBuf::from(format!("{}_{}.png", stem.display(), s.suffix())))
        };
        let left = self.screens().into_iter().map(name).collect();
        self.tour = Some(Tour { t, left, frames: 0, saved: Vec::new() });
    }

    /// Saves the view that was captured, and goes on to the next one.
    fn screen_taken(&mut self, img: &egui::ColorImage) {
        let Some(tour) = &mut self.tour else { return };
        if let Some((_, path)) = tour.left.pop_front() {
            tour.saved.push(match capture::save_image(img, &path) {
                Ok(()) => format!("saved {}", path.display()),
                Err(e) => e,
            });
        }
        tour.frames = 0;
        if tour.left.is_empty() {
            set_status(&self.session.board, tour.saved.join(", "));
            self.tour = None;
        }
    }

    /// Before drawing: takes delivered screenshots and moves the hold on.
    fn capture_begin(&mut self, t: u64) {
        while let Ok((shot, img)) = self.taken.try_recv() {
            match shot {
                Shot::Sync(t) => {
                    self.in_flight = false;
                    self.on_frame(t, &img);
                }
                Shot::Manual(path) => {
                    let status = match capture::save_image(&img, &path) {
                        Ok(()) => format!("saved {}", path.display()),
                        Err(e) => e,
                    };
                    set_status(&self.session.board, status);
                }
                Shot::Screen => self.screen_taken(&img),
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
        if let Some(tour) = &mut self.tour {
            // Scheduled captures wait: they are of the window as the user has it.
            tour.frames += 1;
            if tour.frames == SETTLE {
                self.shoot(ctx, Shot::Screen);
            }
            return;
        }
        let alive = !self.session.ctrl.quitting();
        let held = self.hold.is_some_and(|h| t >= h);
        let wall = self.clips.iter().any(|c| !c.done && !c.scaled && t >= c.start && t < c.stop);
        if alive && !self.in_flight && (held || wall) {
            self.in_flight = true;
            self.shoot(ctx, Shot::Sync(t));
        }
        let pending = !self.shots.is_empty() || self.clips.iter().any(|c| !c.done);
        let at_end = self.stop_at.is_none() || self.stopped_at_end;
        if self.exit && !self.exiting && !pending && at_end && !self.in_flight {
            self.exiting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// RV1 and the user switches SW1/SW2, driven through the harness.
    fn input_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("inputs").show(ui, |ui| {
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

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("menu").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button("File", |ui| {
                    self.select_button(ui);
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
                    self.pane_switches(ui);
                    ui.add_enabled(self.panes.xcp_open(), egui::Checkbox::new(&mut self.panes.xcp_out, "Undock XCP"));
                    ui.add_enabled(self.panes.debugger_open(), egui::Checkbox::new(&mut self.panes.debugger_out, "Undock Debugger"));
                    ui.separator();
                    ui.add_enabled(self.show_board, egui::Checkbox::new(&mut self.show_plot, "Plot"));
                    ui.checkbox(&mut self.show_can, "CAN Frames");
                    ui.add_enabled(
                        self.show_can,
                        egui::Checkbox::new(&mut self.can_popped, "Pop out CAN Frames"),
                    );
                    ui.separator();
                    if ui.add_enabled(self.show_board, egui::Button::new("⟳ Rotate board")).clicked() {
                        self.rotation = (self.rotation + 1) % 4;
                    }
                });
            });
        });
    }

    /// Two rows. Top: running the simulation (run control, speed, time,
    /// start and stop). Bottom: getting data out (screenshot, video, recording) and
    /// the connections (GDB, CAN).
    fn tool_bar(&mut self, ui: &mut egui::Ui, t: u64, speedup: f64) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("tools").show(ui, |ui| {
            let running = self.session.ctrl.running();
            let alive = !self.session.ctrl.quitting();
            ui.horizontal_wrapped(|ui| {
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
                if ui
                    .button("⟲ Reset")
                    .on_hover_text("Load the ELF again and start it. With the Debugger pane open it waits for the debugger")
                    .clicked()
                {
                    self.load(self.elf.clone());
                }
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
            ui.horizontal_wrapped(|ui| {
                self.select_button(ui);
                ui.separator();
                self.pane_switches(ui);
                ui.separator();
                if ui
                    .add_enabled(self.show_board, egui::Button::new("⟳ Rotate"))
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
                    self.shoot(&ctx, Shot::Manual(path));
                }
                let views = self.screens();
                let names = views.iter().map(|s| format!("_{}.png", s.suffix())).collect::<Vec<_>>().join(", ");
                if ui
                    .add_enabled(!views.is_empty() && self.tour.is_none(), egui::Button::new("📷 All views"))
                    .on_hover_text(format!("Show each open view in the whole window and save it in the working directory: {names}"))
                    .clicked()
                {
                    self.shoot_screens(t);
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
        let mut load_dbc = false;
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
            load_dbc = ui.button("Load DBC…").clicked();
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
        if load_dbc {
            // The simulation needs the board while the dialog is open.
            drop(board);
            let picked = dialog("Load DBC", self.elf.parent()).add_filter("CAN database", &["dbc", "DBC"]).pick_file();
            if let Some(p) = picked {
                self.notice = None;
                self.load_dbc(&[p]);
            }
            return;
        }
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
        let d7 = chip::d7_states().map(|on| {
            let color = egui::ColorImage::from_rgba_unmultiplied([chip::D7_PIXELS; 2], &chip::d7_image(on));
            cc.egui_ctx.load_texture("d7", color, egui::TextureOptions::LINEAR)
        });
        let can = CanBind::parse(&cfg.sim.can);
        let mut plot = plot::Plot::new(cfg.plot.window.clamp(0.01, HIST_S));
        for s in &cfg.plot.signals {
            for a in s.axis.iter().filter_map(|a| plot::Axis::parse(a)) {
                plot.set(&s.name, a);
            }
        }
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
        let (deliver, taken) = channel();
        let mut view = Self {
            session: Session::stopped(),
            elf: cfg.sim.elf[0].clone(),
            notice: None,
            can_custom: match &can {
                CanBind::Iface(i) => i.clone(),
                _ => "slcan0".into(),
            },
            can_bind: can,
            texture,
            d7,
            show_can: true,
            can_popped: true,
            rotation: chip::START_ROTATION,
            decoder: None,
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
            tour: None,
            hold: None,
            stop_at: cfg.sim.stop_at.map(config::secs_ns),
            stopped_at_end: false,
            exit: cfg.sim.exit,
            exiting: false,
            finishing: Vec::new(),
            plot,
            show_plot: cfg.plot.show,
            show_board: cfg.panes.board,
            panes: panes::Panes::default(),
            taken,
            deliver,
        };
        if cfg.panes.xcp {
            view.open_xcp();
        }
        if cfg.panes.debugger {
            view.open_debugger();
        }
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
        if let Some(p) = cfg.sim.dbc {
            view.load_dbc(&[p]);
        }
        view
    }
}

impl eframe::App for View {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        ctx.request_repaint();
        let board = self
            .session
            .board
            .lock()
            .expect("board lock")
            .clone_lights();
        self.capture_begin(board.t);
        self.panes.poll();
        if !self.panes.attaching() {
            self.session.ctrl.update(|s| s.debug_wait = false);
        }
        self.menu_bar(ui);
        self.tool_bar(ui, board.t, board.speedup);
        self.input_bar(ui);
        if let Some(n) = self.notice.clone() {
            egui::Panel::top("notice").show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui.small_button("✕").on_hover_text("Close").clicked() {
                        self.notice = None;
                    }
                    ui.colored_label(ui.visuals().warn_fg_color, n);
                });
            });
        }
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.label(&board.status);
        });
        let frames = std::mem::take(&mut self.session.board.lock().expect("board lock").frames);
        if let Some(d) = &mut self.decoder {
            frames.iter().for_each(|f| d.feed(f));
        }
        // The view that is captured now has the window to itself.
        let alone = self.tour.as_ref().and_then(|tour| tour.left.front()).map(|(s, _)| *s);
        let tool = alone.filter(|s| *s != Screen::Sil);
        if tool.is_none() {
            self.can_window(&ctx);
        }
        if self.show_can && !self.can_popped && tool.is_none() {
            // Docked under everything; drag the top edge to resize it.
            egui::Panel::bottom("can")
                .resizable(true)
                .default_size(220.0)
                .min_size(80.0)
                .max_size(ctx.content_rect().height() * 0.8)
                .show(ui, |ui| self.can_contents(ui));
        }
        let note = (!self.session.ctrl.running()).then_some("Stopped. ▶ Run lets the program go on, for XCP and the debugger too.");
        let of = self.elf.file_name().unwrap_or_default().to_string_lossy().into_owned();
        self.panes.show_undocked(&ctx, &mut self.plot.window, note, &of, tool);
        let width = ui.available_width();
        let docked = self.panes.docked();
        if let Some(tool) = tool {
            self.panes.show_alone(ui, &mut self.plot.window, note, tool);
        } else if !self.show_board {
            if docked {
                self.panes.show(ui, &mut self.plot.window, note, false);
            } else {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.centered_and_justified(|ui| ui.weak("Nothing is docked here. Board, XCP and Debugger in the toolbar open a view."));
                });
            }
        } else if docked && alone.is_none() {
            // The tools get the most room: the board stands above the plot beside them.
            egui::Panel::left("board")
                .resizable(true)
                .default_size(width * 0.28)
                .min_size(240.0)
                .show(ui, |ui| {
                    if self.show_plot {
                        egui::Panel::bottom("plot")
                            .resizable(true)
                            .default_size(ui.available_height() * 0.6)
                            .min_size(160.0)
                            .show(ui, |ui| self.plot_contents(ui));
                    }
                    egui::CentralPanel::default().show(ui, |ui| self.board_view(ui, &board));
                });
            self.panes.show(ui, &mut self.plot.window, note, true);
        } else {
            if self.show_plot {
                egui::Panel::right("plot")
                    .resizable(true)
                    .default_size(width * 0.38)
                    .min_size(260.0)
                    .show(ui, |ui| self.plot_contents(ui));
            }
            egui::CentralPanel::default().show(ui, |ui| self.board_view(ui, &board));
        }
        self.capture_end(&ctx, board.t);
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

impl View {
    /// The channel table and the plot.
    fn plot_contents(&mut self, ui: &mut egui::Ui) {
        let b = self.session.board.lock().expect("board lock");
        self.plot.learn(&b.cal);
        ui.horizontal(|ui| {
            ui.strong("Channels");
            ui.label("Time scale");
            ui.add(
                egui::DragValue::new(&mut self.plot.window)
                    .range(0.01..=HIST_S)
                    .speed(0.05)
                    .max_decimals(3)
                    .suffix(" s"),
            )
            .on_hover_text("Time scale: seconds of virtual time across this plot and that of the XCP pane");
        });
        self.plot.table(ui, &b.hist, &b.cal);
        ui.separator();
        self.plot.draw(ui, &b.hist, &b.cal, b.t as f64 / 1e9);
    }

    /// The photograph of the board, with its lights.
    fn board_view(&self, ui: &mut egui::Ui, board: &Board) {
        let available = ui.available_size();
        let rot = self.rotation;
        let mut image_size = self.texture.resolution_vec2();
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
        let mut mesh = egui::Mesh::with_texture(self.d7[chip::d7_index([board.red, board.green, board.blue])].id());
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
            let (x, y) = (D7_X + (2.0 * u - 1.0) * chip::D7_HALF.0, D7_Y + (2.0 * v - 1.0) * chip::D7_HALF.1);
            mesh.vertices.push(egui::epaint::Vertex { pos: at(egui::vec2(x, y)), uv: egui::pos2(u, v), color: egui::Color32::WHITE });
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        ui.painter().add(egui::Shape::mesh(mesh));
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
fn simulate(board: Arc<Mutex<Board>>, ctrl: Arc<Ctrl>, bus: &bus::Bus, setup: Setup) {
    // A crash of the simulator ends the session, not the window.
    let run = std::panic::AssertUnwindSafe(|| simulate_inner(&board, &ctrl, bus, setup));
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

fn simulate_inner(board: &Mutex<Board>, ctrl: &Ctrl, bus: &bus::Bus, mut setup: Setup) -> Result<(), String> {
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
        bus.give(t, &frames);
        {
            let mut b = board.lock().expect("board lock");
            b.sync(t, lights);
            for f in &frames {
                b.can_frame(&chip::candump_log(f), &mut snoop);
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
            if let Some(port) = ctrl.debug_on.lock().expect("debug lock").take() {
                machine.debug_on(port);
            }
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
        for f in bus.take() {
            machine.send(f)?;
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
        while self.hist.front().is_some_and(|s| s.t + config::secs_ns(HIST_S) < t) {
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
                debugger: None,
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

    /// Draws one frame and returns the texts in it.
    fn texts(v: &mut View, ctx: &egui::Context) -> String {
        let mut frame = eframe::Frame::_new_kittest();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 820.0))),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| eframe::App::ui(v, ui, &mut frame));
        let text = |s: &egui::epaint::ClippedShape| match &s.shape {
            egui::Shape::Text(t) => Some(t.galley.text().to_string()),
            _ => None,
        };
        let texts = out.shapes.iter().filter_map(text).collect::<Vec<_>>().join("\n");
        out.drop_without_applying_deltas();
        texts
    }

    /// An ELF brings the A2L and DBC files of its folder.
    #[test]
    fn select_an_elf() {
        let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/wasm/programs/Buttons_Pot_CAN_MPC5744P.elf");
        let root = std::env::temp_dir().join(format!("sil-select-{}", std::process::id()));
        for d in ["full", "bare"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
            std::fs::copy(&from, root.join(d).join("App.elf")).unwrap();
        }
        let (full, bare) = (root.join("full/App.elf"), root.join("bare/App.elf"));
        let a2l = root.join("full/names.a2l");
        std::fs::write(&a2l, "").unwrap();
        std::fs::write(root.join("full/bad.dbc"), "nothing").unwrap();
        std::fs::write(root.join("full/bus.dbc"), "BO_ 291 Pot: 8 Board\n").unwrap();
        std::fs::write(root.join("full/lamp.dbc"), "BO_ 292 Lamp: 8 Board\n").unwrap();

        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        cfg.sim.elf.push(from);
        (cfg.sim.can, cfg.sim.start) = ("off".into(), false);
        let mut v = View::new(&eframe::CreationContext::_new_kittest(ctx.clone()), cfg, Vec::new());
        // egui lays out the second row of the toolbar after the first frame.
        texts(&mut v, &ctx);
        let t = texts(&mut v, &ctx);
        assert!(t.contains("Select ELF…"), "{t}");

        v.select_elf(full.clone());
        assert_eq!((&v.elf, v.a2l()), (&full, Some(a2l.clone())));
        let d = v.decoder.as_ref().unwrap();
        assert_eq!((d.name.as_str(), d.dbc.messages.len()), ("bus.dbc, lamp.dbc", 2));
        assert!(!v.session.ctrl.quitting());
        texts(&mut v, &ctx);
        assert!(texts(&mut v, &ctx).contains("bad.dbc"));

        // What is not an ELF changes nothing.
        v.select_elf(a2l.clone());
        assert_eq!((&v.elf, v.a2l()), (&full, Some(a2l)));
        assert!(v.notice.as_ref().unwrap().contains("not an ELF"));

        // Nothing of the program before is left.
        v.select_elf(bare.clone());
        assert_eq!((&v.elf, v.a2l(), &v.notice), (&bare, None, &None));
        assert!(v.decoder.is_none());
        v.session.end();
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The board can be hidden, and a tool undocked and docked again.
    #[test]
    fn board_and_docking() {
        let elf = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/wasm/programs/Buttons_Pot_CAN_MPC5744P.elf");
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        cfg.sim.elf.push(elf);
        (cfg.sim.can, cfg.sim.start, cfg.panes.xcp) = ("off".into(), false, true);
        let mut v = View::new(&eframe::CreationContext::_new_kittest(ctx.clone()), cfg, Vec::new());
        let draw = |v: &mut View| {
            texts(v, &ctx);
            texts(v, &ctx)
        };
        let has = |t: &str, line: &str| t.lines().any(|l| l == line);
        // "Channels" heads the plot of the board.
        let t = draw(&mut v);
        assert!(has(&t, "Channels") && has(&t, "Undock"), "{t}");
        v.show_board = false;
        let t = draw(&mut v);
        assert!(!has(&t, "Channels") && has(&t, "Undock"), "{t}");

        // Undocked it stays open, and leaves the main window to the rest.
        v.panes.xcp_out = true;
        let t = draw(&mut v);
        assert!(has(&t, "Dock") && !has(&t, "Undock") && t.contains("Nothing is docked"), "{t}");
        assert!(v.panes.xcp_open() && !v.panes.docked());
        v.show_board = true;
        let t = draw(&mut v);
        assert!(has(&t, "Channels") && has(&t, "Dock"), "{t}");
        v.panes.xcp_out = false;
        assert!(has(&draw(&mut v), "Undock") && v.panes.docked());
    }

    /// Each open view is captured alone, to a file of its own, and then the
    /// window is as before.
    #[test]
    fn captures_every_view() {
        let elf = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/wasm/programs/Buttons_Pot_CAN_MPC5744P.elf");
        let dir = std::env::temp_dir().join(format!("sil-views-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        cfg.sim.elf.push(elf);
        (cfg.sim.can, cfg.sim.start, cfg.panes.xcp) = ("off".into(), false, true);
        let mut v = View::new(&eframe::CreationContext::_new_kittest(ctx.clone()), cfg, Vec::new());
        v.panes.xcp_out = true;
        let has = |t: &str, line: &str| t.lines().any(|l| l == line);
        let image = Arc::new(egui::ColorImage::filled([4, 4], egui::Color32::RED));
        assert_eq!(v.screens(), [Screen::Sil, Screen::Xcp]);

        v.shoot_screens(1_500_000_000);
        let names = ["sil", "xcp"].map(|s| format!("Buttons_Pot_CAN_MPC5744P_1.500s_{s}.png"));
        let left = &mut v.tour.as_mut().unwrap().left;
        assert!(left.iter().map(|(_, p)| p).eq(names.iter().map(Path::new)));
        left.iter_mut().for_each(|(_, p)| *p = dir.join(&*p));
        assert_eq!(v.next_hold(), Some(1_500_000_000));
        texts(&mut v, &ctx);
        assert!(has(&texts(&mut v, &ctx), "Channels"));
        v.deliver.send((Shot::Screen, Arc::clone(&image))).unwrap();
        texts(&mut v, &ctx);
        let t = texts(&mut v, &ctx);
        assert!(!has(&t, "Channels") && has(&t, "Dock"), "{t}");
        v.deliver.send((Shot::Screen, image)).unwrap();
        texts(&mut v, &ctx);
        let t = texts(&mut v, &ctx);
        assert!(has(&t, "Channels") && has(&t, "Dock"), "{t}");
        assert!(v.tour.is_none() && v.panes.xcp_out && v.next_hold().is_none());
        assert!(names.iter().all(|n| dir.join(n).is_file()));

        // A view that is not open gets no file.
        v.show_board = false;
        assert_eq!(v.screens(), [Screen::Xcp]);
        std::fs::remove_dir_all(&dir).unwrap();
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
}
